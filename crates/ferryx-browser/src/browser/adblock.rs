//! Native network-level ad & tracker blocker with EasyList-style rule parsing, O(labels)
//! domain-suffix matching, per-profile configuration, per-site exceptions, per-tab blocked
//! counters, and atomic persistence in `<data>/browser/adblock.json`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

use super::vault::store::write_durably;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Filename of the persisted adblock configuration under `<data>/browser/`.
pub const ADBLOCK_FILE: &str = "adblock.json";
const ADBLOCK_SCHEMA_VERSION: u32 = 1;
const MAX_RECENT_BLOCKED_DOMAINS: usize = 64;

/// Curated built-in ad network and telemetry/tracker domains (kept safe against breaking core
/// site functionality or OAuth/CDN infrastructure).
pub const DEFAULT_BLOCKED_DOMAINS: &[&str] = &[
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "adservice.google.com",
    "google-analytics.com",
    "googletagservices.com",
    "pagead2.googlesyndication.com",
    "tpc.googlesyndication.com",
    "adnxs.com",
    "adsrvr.org",
    "advertising.com",
    "adroll.com",
    "adform.net",
    "adcolony.com",
    "admob.com",
    "amazon-adsystem.com",
    "assoc-amazon.com",
    "taboola.com",
    "outbrain.com",
    "criteo.com",
    "criteo.net",
    "pubmatic.com",
    "rubiconproject.com",
    "openx.net",
    "casalemedia.com",
    "indexww.com",
    "media.net",
    "moatads.com",
    "quantserve.com",
    "scorecardresearch.com",
    "comscore.com",
    "chartbeat.com",
    "chartbeat.net",
    "hotjar.com",
    "fullstory.com",
    "mouseflow.com",
    "crazyegg.com",
    "luckyorange.com",
    "mixpanel.com",
    "segment.io",
    "segment.com",
    "amplitude.com",
    "clarity.ms",
    "bat.bing.com",
    "ads.linkedin.com",
    "px.ads.linkedin.com",
    "analytics.tiktok.com",
    "ads.tiktok.com",
    "tr.snapchat.com",
    "ads-twitter.com",
    "static.ads-twitter.com",
    "analytics.twitter.com",
    "pixel.facebook.com",
    "an.facebook.com",
    "ads.yahoo.com",
    "analytics.yahoo.com",
    "ads.pinterest.com",
    "ct.pinterest.com",
    "ads.reddit.com",
    "events.reddit.com",
    "pixel.redditmedia.com",
    "doubleverify.com",
    "iasds01.com",
    "adsafeprotected.com",
    "demdex.net",
    "omtrdc.net",
    "2o7.net",
    "krxd.net",
    "bluekai.com",
    "rlcdn.com",
    "exelator.com",
    "eyeota.net",
    "lotame.com",
    "crwdcntrl.net",
    "tapad.com",
    "bidswitch.net",
    "sharethrough.com",
    "smartadserver.com",
    "yieldmo.com",
    "triplelift.com",
    "33across.com",
    "sovrn.com",
    "lijit.com",
    "gumgum.com",
    "teads.tv",
    "spotxchange.com",
    "springserve.com",
    "popads.net",
    "popcash.net",
    "propellerads.com",
    "revcontent.com",
    "mgid.com",
    "zedo.com",
    "serving-sys.com",
    "sizmek.com",
    "flashtalking.com",
    "innovid.com",
    "zemanta.com",
    "adjust.com",
    "appsflyer.com",
    "kochava.com",
    "singular.net",
];

/// Network resource classification for rule matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResourceKind {
    Document,
    SubDocument,
    Script,
    Image,
    Stylesheet,
    Font,
    Media,
    Xhr,
    Ping,
    Other,
}

/// Decision returned by [`AdblockEngine::should_block`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockDecision {
    Allow,
    Block { domain: String },
}

/// Snapshot shipped to the CEF engine process via `Command::AdblockConfig`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdblockEngineSnapshot {
    pub enabled: bool,
    pub blocked_domains: Vec<String>,
    pub allowed_hosts: Vec<String>,
    #[serde(default)]
    pub exception_domains: Vec<String>,
}

/// Per-tab blocked request statistics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabBlockStats {
    pub blocked_count: u64,
    pub recent_domains: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum AdblockError {
    #[error("invalid host or site exception: {0}")]
    InvalidHost(String),
    #[error("adblock configuration is corrupted: {0}")]
    Corrupted(String),
    #[error("adblock I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Default)]
struct RuleModifiers {
    third_party: Option<bool>,
    allowed_types: Vec<ResourceKind>,
    excluded_types: Vec<ResourceKind>,
    include_domains: Vec<String>,
    exclude_domains: Vec<String>,
}

impl RuleModifiers {
    fn is_unrestricted(&self) -> bool {
        self.third_party.is_none()
            && self.allowed_types.is_empty()
            && self.excluded_types.is_empty()
            && self.include_domains.is_empty()
            && self.exclude_domains.is_empty()
    }

    fn matches(&self, is_third_party: bool, page_host: Option<&str>, resource: ResourceKind) -> bool {
        if let Some(required_tp) = self.third_party {
            if required_tp != is_third_party {
                return false;
            }
        }
        if !self.allowed_types.is_empty() && !self.allowed_types.contains(&resource) {
            return false;
        }
        if self.excluded_types.contains(&resource) {
            return false;
        }
        if !self.include_domains.is_empty() {
            let Some(host) = page_host else {
                return false;
            };
            if !self
                .include_domains
                .iter()
                .any(|d| host_matches_domain(host, d))
            {
                return false;
            }
        }
        if !self.exclude_domains.is_empty() {
            if let Some(host) = page_host {
                if self
                    .exclude_domains
                    .iter()
                    .any(|d| host_matches_domain(host, d))
                {
                    return false;
                }
            }
        }
        true
    }
}

#[derive(Debug, Clone)]
enum RulePattern {
    /// Domain anchor (`||example.com^` or `||example.com/ads/*`).
    DomainAnchor {
        domain: String,
        path_pattern: Option<String>,
    },
    /// Generic substring / `*` wildcard rule against the lowercased URL.
    Substring(String),
}

#[derive(Debug, Clone)]
struct ParsedRule {
    is_exception: bool,
    pattern: RulePattern,
    modifiers: RuleModifiers,
}

/// Compiled network filter rules with O(labels) domain-suffix fast paths.
#[derive(Debug, Clone, Default)]
struct CompiledRules {
    /// Fast-path pure `||domain^` block rules (no modifiers/path).
    blocked_domains: HashSet<String>,
    /// Fast-path pure `@@||domain^` exception rules (no modifiers/path).
    exception_domains: HashSet<String>,
    /// Domain-anchored rules carrying path patterns or `$` modifiers.
    domain_block_rules: HashMap<String, Vec<ParsedRule>>,
    domain_exception_rules: HashMap<String, Vec<ParsedRule>>,
    /// Non-domain substring/wildcard rules.
    pattern_block_rules: Vec<ParsedRule>,
    pattern_exception_rules: Vec<ParsedRule>,
}

impl CompiledRules {
    fn from_defaults_and_custom(custom_rules: &[String]) -> Self {
        let mut compiled = Self::default();
        for &domain in DEFAULT_BLOCKED_DOMAINS {
            compiled.blocked_domains.insert(domain.to_string());
        }
        for line in custom_rules {
            if let Some(rule) = parse_easylist_rule(line) {
                compiled.insert(rule);
            }
        }
        compiled
    }

    fn insert(&mut self, rule: ParsedRule) {
        match &rule.pattern {
            RulePattern::DomainAnchor {
                domain,
                path_pattern: None,
            } if rule.modifiers.is_unrestricted() => {
                if rule.is_exception {
                    self.exception_domains.insert(domain.clone());
                } else {
                    self.blocked_domains.insert(domain.clone());
                }
            }
            RulePattern::DomainAnchor { domain, .. } => {
                let map = if rule.is_exception {
                    &mut self.domain_exception_rules
                } else {
                    &mut self.domain_block_rules
                };
                map.entry(domain.clone()).or_default().push(rule);
            }
            RulePattern::Substring(_) => {
                if rule.is_exception {
                    self.pattern_exception_rules.push(rule);
                } else {
                    self.pattern_block_rules.push(rule);
                }
            }
        }
    }

    fn is_exception(
        &self,
        req_host: &str,
        req_url_lower: &str,
        req_path_lower: &str,
        is_third_party: bool,
        page_host: Option<&str>,
        resource: ResourceKind,
    ) -> bool {
        if find_domain_in_set(req_host, &self.exception_domains).is_some() {
            return true;
        }
        if domain_rules_match(
            req_host,
            &self.domain_exception_rules,
            req_path_lower,
            is_third_party,
            page_host,
            resource,
        )
        .is_some()
        {
            return true;
        }
        self.pattern_exception_rules.iter().any(|rule| {
            rule_matches_url(rule, req_url_lower, req_path_lower, is_third_party, page_host, resource)
        })
    }

    fn match_block(
        &self,
        req_host: &str,
        req_url_lower: &str,
        req_path_lower: &str,
        is_third_party: bool,
        page_host: Option<&str>,
        resource: ResourceKind,
    ) -> Option<String> {
        if let Some(domain) = find_domain_in_set(req_host, &self.blocked_domains) {
            return Some(domain.to_string());
        }
        if let Some(domain) = domain_rules_match(
            req_host,
            &self.domain_block_rules,
            req_path_lower,
            is_third_party,
            page_host,
            resource,
        ) {
            return Some(domain.to_string());
        }
        if self.pattern_block_rules.iter().any(|rule| {
            rule_matches_url(rule, req_url_lower, req_path_lower, is_third_party, page_host, resource)
        }) {
            return Some(req_host.to_string());
        }
        None
    }

    /// Exports effective fast-path blocked domains (excluding any domain covered by a pure
    /// domain exception suffix) for the CEF engine.
    fn effective_blocked_domains(&self) -> Vec<String> {
        let mut domains: Vec<String> = self
            .blocked_domains
            .iter()
            .filter(|d| find_domain_in_set(d, &self.exception_domains).is_none())
            .cloned()
            .collect();
        domains.sort();
        domains
    }

    /// Exports pure domain exception rules (e.g. `@@||allowed.doubleclick.net^`) so the CEF
    /// engine can honor subdomain exceptions overriding a blocked parent domain.
    fn effective_exception_domains(&self) -> Vec<String> {
        let mut exceptions: Vec<String> = self.exception_domains.iter().cloned().collect();
        exceptions.sort();
        exceptions
    }
}

fn domain_rules_match<'a>(
    host: &str,
    map: &'a HashMap<String, Vec<ParsedRule>>,
    req_path_lower: &str,
    is_third_party: bool,
    page_host: Option<&str>,
    resource: ResourceKind,
) -> Option<&'a str> {
    if map.is_empty() {
        return None;
    }
    let mut candidate = host;
    loop {
        if let Some((key, rules)) = map.get_key_value(candidate) {
            if rules.iter().any(|rule| {
                rule_matches_url(rule, "", req_path_lower, is_third_party, page_host, resource)
            }) {
                return Some(key.as_str());
            }
        }
        match candidate.split_once('.') {
            Some((_, rest)) if !rest.is_empty() => candidate = rest,
            _ => return None,
        }
    }
}

fn rule_matches_url(
    rule: &ParsedRule,
    req_url_lower: &str,
    req_path_lower: &str,
    is_third_party: bool,
    page_host: Option<&str>,
    resource: ResourceKind,
) -> bool {
    if !rule.modifiers.matches(is_third_party, page_host, resource) {
        return false;
    }
    match &rule.pattern {
        RulePattern::DomainAnchor {
            path_pattern: None, ..
        } => true,
        RulePattern::DomainAnchor {
            path_pattern: Some(pat),
            ..
        } => wildcard_match_prefix(req_path_lower, pat),
        RulePattern::Substring(pat) => wildcard_contains(req_url_lower, pat),
    }
}

/// Anchored prefix wildcard matcher for `DomainAnchor` path patterns (`||example.com/ads/*` must
/// match from the start of the path, not at an arbitrary inner substring).
fn wildcard_match_prefix(haystack: &str, pattern: &str) -> bool {
    if pattern.is_empty() {
        return true;
    }
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let mut remainder = if first.is_empty() {
        haystack
    } else {
        let Some(end) = match_separator_aware_at_start(haystack, first) else {
            return false;
        };
        &haystack[end..]
    };
    for part in parts {
        if part.is_empty() {
            continue;
        }
        if let Some(end) = find_separator_aware(remainder, part) {
            remainder = &remainder[end..];
        } else {
            return false;
        }
    }
    true
}

fn match_separator_aware_at_start(haystack: &str, needle: &str) -> Option<usize> {
    if !needle.contains('^') {
        return haystack.starts_with(needle).then_some(needle.len());
    }
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    let mut hi = 0;
    for &nb in n {
        if nb == b'^' {
            if hi == h.len() {
                continue;
            }
            if is_separator_byte(h[hi]) {
                hi += 1;
            } else {
                return None;
            }
        } else if hi < h.len() && h[hi] == nb {
            hi += 1;
        } else {
            return None;
        }
    }
    haystack.is_char_boundary(hi).then_some(hi)
}

/// Wildcard substring matcher supporting `*` and `^` separator tokens from EasyList syntax.
fn wildcard_contains(haystack: &str, pattern: &str) -> bool {
    if pattern.is_empty() {
        return true;
    }
    // Split on `*` into ordered literals that must appear sequentially.
    let mut remainder = haystack;
    for part in pattern.split('*') {
        if part.is_empty() {
            continue;
        }
        if let Some(end) = find_separator_aware(remainder, part) {
            remainder = &remainder[end..];
        } else {
            return false;
        }
    }
    true
}

fn is_separator_byte(byte: u8) -> bool {
    byte < 0x80 && !(byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'%'))
}

fn find_separator_aware(haystack: &str, needle: &str) -> Option<usize> {
    if !needle.contains('^') {
        return haystack.find(needle).map(|idx| idx + needle.len());
    }
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    'outer: for start in 0..=h.len() {
        if !haystack.is_char_boundary(start) {
            continue;
        }
        let mut hi = start;
        for &nb in n {
            if nb == b'^' {
                if hi == h.len() {
                    // `^` matches end of URL.
                    continue;
                }
                if is_separator_byte(h[hi]) {
                    hi += 1;
                } else {
                    continue 'outer;
                }
            } else if hi < h.len() && h[hi] == nb {
                hi += 1;
            } else {
                continue 'outer;
            }
        }
        if haystack.is_char_boundary(hi) {
            return Some(hi);
        }
    }
    None
}

/// Normalizes a hostname or URL into a clean lowercase ASCII host.
pub fn normalize_host(host_or_url: &str) -> Result<String, AdblockError> {
    let trimmed = host_or_url.trim();
    if trimmed.is_empty() {
        return Err(AdblockError::InvalidHost("host is empty".into()));
    }
    let candidate = if trimmed.contains("://") {
        let parsed = url::Url::parse(trimmed)
            .map_err(|_| AdblockError::InvalidHost(trimmed.to_string()))?;
        parsed
            .host_str()
            .ok_or_else(|| AdblockError::InvalidHost(trimmed.to_string()))?
            .to_string()
    } else {
        // Strip optional path/port if user passed `example.com/foo`, `example.com:8080`, or `[::1]:8080`.
        let without_path = trimmed.split(['/', '?', '#']).next().unwrap_or("");
        let without_port = if without_path.starts_with('[') {
            let Some(end) = without_path.find(']') else {
                return Err(AdblockError::InvalidHost(trimmed.to_string()));
            };
            let rest = &without_path[end + 1..];
            if !rest.is_empty()
                && !rest
                    .strip_prefix(':')
                    .is_some_and(|port| !port.is_empty() && port.parse::<u16>().is_ok())
            {
                return Err(AdblockError::InvalidHost(trimmed.to_string()));
            }
            let inner = &without_path[1..end];
            if inner.parse::<std::net::Ipv6Addr>().is_err() {
                return Err(AdblockError::InvalidHost(trimmed.to_string()));
            }
            &without_path[..=end]
        } else {
            without_path.split(':').next().unwrap_or("")
        };
        without_port.to_string()
    };
    let lower = candidate.trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty()
        || lower.len() > 253
        || lower.starts_with('.')
        || lower.contains("..")
        || lower
            .bytes()
            .any(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'[' | b']' | b':')))
    {
        return Err(AdblockError::InvalidHost(trimmed.to_string()));
    }
    Ok(lower)
}

/// Fast O(labels) domain-suffix membership lookup (e.g. `a.b.doubleclick.net` -> `doubleclick.net`).
pub fn find_domain_in_set<'a>(host: &str, set: &'a HashSet<String>) -> Option<&'a str> {
    if set.is_empty() || host.is_empty() {
        return None;
    }
    let mut candidate = host;
    loop {
        if let Some(found) = set.get(candidate) {
            return Some(found.as_str());
        }
        match candidate.split_once('.') {
            Some((_, rest)) if !rest.is_empty() => candidate = rest,
            _ => return None,
        }
    }
}

fn host_matches_domain(host: &str, domain: &str) -> bool {
    host == domain
        || (host.len() > domain.len()
            && host.ends_with(domain)
            && host.as_bytes()[host.len() - domain.len() - 1] == b'.')
}

/// Approximates eTLD+1 registrable domain for `$third-party` evaluation.
fn registrable_site(host: &str) -> &str {
    let trimmed = host.trim_end_matches('.');
    if trimmed.parse::<std::net::IpAddr>().is_ok() {
        return trimmed;
    }
    let labels: Vec<&str> = trimmed.split('.').collect();
    if labels.len() <= 2 {
        return trimmed;
    }
    let last_two = &trimmed[trimmed.len() - (labels[labels.len() - 2].len() + 1 + labels[labels.len() - 1].len())..];
    let is_common_second_level = matches!(
        last_two,
        "co.uk" | "org.uk" | "gov.uk" | "ac.uk" | "com.au" | "co.jp" | "co.kr" | "com.br" | "com.cn"
    );
    let keep = if is_common_second_level && labels.len() >= 3 {
        3
    } else {
        2
    };
    let start_idx = labels.len() - keep;
    let offset: usize = labels[..start_idx].iter().map(|l| l.len() + 1).sum();
    &trimmed[offset..]
}

fn is_third_party_request(req_host: &str, page_host: Option<&str>) -> bool {
    match page_host {
        Some(page) if !page.is_empty() => registrable_site(req_host) != registrable_site(page),
        _ => false,
    }
}

/// Parses a single EasyList-style network filter line. Returns `None` for comments, empty lines,
/// headers (`[Adblock ...]`), cosmetic hiding rules (`##`), or invalid rules.
fn parse_easylist_rule(raw_line: &str) -> Option<ParsedRule> {
    let line = raw_line.trim();
    if line.is_empty()
        || line.starts_with('!')
        || (line.starts_with('[') && line.ends_with(']'))
        || line.contains("##")
        || line.contains("#@#")
        || line.contains("#?#")
    {
        return None;
    }

    let (is_exception, body) = match line.strip_prefix("@@") {
        Some(rest) => (true, rest),
        None => (false, line),
    };
    if body.is_empty() {
        return None;
    }

    let (pattern_raw, modifiers) = match body.rsplit_once('$') {
        Some((pat, opts))
            if !pat.is_empty()
                && !opts.is_empty()
                && (!opts.contains('/') || looks_like_value_modifier(opts)) =>
        {
            (pat, parse_modifiers(opts)?)
        }
        _ => (body, RuleModifiers::default()),
    };

    let pattern = if let Some(rest) = pattern_raw.strip_prefix("||") {
        // Extract domain up to `^`, `/`, `*`, `?`, `:`, or end.
        let end = rest
            .find(['^', '/', '*', '?', ':'])
            .unwrap_or(rest.len());
        let delim = rest.as_bytes().get(end).copied();
        if delim == Some(b'*') {
            // Do not truncate `||ad*.example.com^` into domain `"ad"`; match as a wildcard
            // substring rule instead (rejecting degenerate pure-wildcard rules like `||*`).
            let cleaned = rest.to_ascii_lowercase();
            if cleaned.is_empty() || cleaned.chars().all(|c| matches!(c, '*' | '^')) {
                return None;
            }
            RulePattern::Substring(cleaned)
        } else {
            let raw_domain = &rest[..end];
            let domain = normalize_host(raw_domain).ok()?;
            let tail = &rest[end..];
            let path_pattern = if tail.is_empty() || tail == "^" {
                None
            } else {
                let trimmed_tail = tail.strip_prefix('^').unwrap_or(tail);
                if trimmed_tail.is_empty() {
                    None
                } else if trimmed_tail.starts_with('?') {
                    // Align `||example.com^?utm=1` with `req_path_lower` (`/?utm=1`).
                    Some(format!("/{}", trimmed_tail.to_ascii_lowercase()))
                } else {
                    Some(trimmed_tail.to_ascii_lowercase())
                }
            };
            RulePattern::DomainAnchor {
                domain,
                path_pattern,
            }
        }
    } else {
        // Strip leading/trailing single `|` URL anchor markers if present.
        let cleaned = pattern_raw
            .trim_start_matches('|')
            .trim_end_matches('|')
            .to_ascii_lowercase();
        if cleaned.is_empty() {
            return None;
        }
        RulePattern::Substring(cleaned)
    };

    Some(ParsedRule {
        is_exception,
        pattern,
        modifiers,
    })
}

fn looks_like_value_modifier(opts: &str) -> bool {
    let lower = opts.trim_start().to_ascii_lowercase();
    [
        "csp=",
        "redirect=",
        "redirect-rule=",
        "removeparam=",
        "rewrite=",
        "replace=",
        "uritransform=",
        "domain=",
        "denyallow=",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn parse_modifiers(raw: &str) -> Option<RuleModifiers> {
    let mut mods = RuleModifiers::default();
    for token in raw.split(',') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        if let Some(domains) = token.strip_prefix("domain=") {
            let mut saw_domain = false;
            for item in domains.split('|') {
                let item = item.trim();
                if item.is_empty() {
                    return None;
                }
                if let Some(excluded) = item.strip_prefix('~') {
                    let host = normalize_host(excluded).ok()?;
                    mods.exclude_domains.push(host);
                } else {
                    let host = normalize_host(item).ok()?;
                    mods.include_domains.push(host);
                }
                saw_domain = true;
            }
            if !saw_domain {
                return None;
            }
            continue;
        }
        let (negated, name) = match token.strip_prefix('~') {
            Some(rest) => (true, rest.to_ascii_lowercase()),
            None => (false, token.to_ascii_lowercase()),
        };
        match name.as_str() {
            "third-party" | "3p" => mods.third_party = Some(!negated),
            "first-party" | "1p" => mods.third_party = Some(negated),
            "script" => push_type(&mut mods, ResourceKind::Script, negated),
            "image" => push_type(&mut mods, ResourceKind::Image, negated),
            "stylesheet" | "css" => push_type(&mut mods, ResourceKind::Stylesheet, negated),
            "subdocument" | "frame" => push_type(&mut mods, ResourceKind::SubDocument, negated),
            "xmlhttprequest" | "xhr" => push_type(&mut mods, ResourceKind::Xhr, negated),
            "ping" | "beacon" => push_type(&mut mods, ResourceKind::Ping, negated),
            "media" => push_type(&mut mods, ResourceKind::Media, negated),
            "font" => push_type(&mut mods, ResourceKind::Font, negated),
            "other" => push_type(&mut mods, ResourceKind::Other, negated),
            // Reject ANY unsupported or unknown semantic modifier (`badfilter`, `document`,
            // `elemhide`, `generichide`, `genericblock`, `popup`, `csp`, `redirect`,
            // `redirect-rule`, `removeparam`, `rewrite`, `webrtc`, `websocket`, etc.) so it
            // can never silently degrade into an unconditional global block or allow rule.
            _ => return None,
        }
    }
    Some(mods)
}

fn push_type(mods: &mut RuleModifiers, kind: ResourceKind, negated: bool) {
    if negated {
        if !mods.excluded_types.contains(&kind) {
            mods.excluded_types.push(kind);
        }
    } else if !mods.allowed_types.contains(&kind) {
        mods.allowed_types.push(kind);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProfileAdblockSettings {
    enabled: bool,
    #[serde(default)]
    site_exceptions: BTreeSet<String>,
    #[serde(default)]
    custom_rules: Vec<String>,
}

impl Default for ProfileAdblockSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            site_exceptions: BTreeSet::new(),
            custom_rules: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AdblockConfigFile {
    version: u32,
    #[serde(default)]
    profiles: BTreeMap<String, ProfileAdblockSettings>,
}

impl Default for AdblockConfigFile {
    fn default() -> Self {
        Self {
            version: ADBLOCK_SCHEMA_VERSION,
            profiles: BTreeMap::new(),
        }
    }
}

struct TabCounter {
    count: u64,
    recent_domains: VecDeque<String>,
}

struct AdblockState {
    config: AdblockConfigFile,
    compiled_default: CompiledRules,
    compiled_profiles: HashMap<String, CompiledRules>,
    tab_counts: HashMap<String, TabCounter>,
}

impl AdblockState {
    fn new(config: AdblockConfigFile) -> Self {
        let compiled_default = CompiledRules::from_defaults_and_custom(&[]);
        let mut compiled_profiles = HashMap::new();
        for (profile, settings) in &config.profiles {
            if !settings.custom_rules.is_empty() {
                compiled_profiles.insert(
                    profile.clone(),
                    CompiledRules::from_defaults_and_custom(&settings.custom_rules),
                );
            }
        }
        Self {
            config,
            compiled_default,
            compiled_profiles,
            tab_counts: HashMap::new(),
        }
    }

    fn rules_for(&self, profile: &str) -> &CompiledRules {
        self.compiled_profiles
            .get(profile)
            .unwrap_or(&self.compiled_default)
    }

    fn rebuild_profile_rules(&mut self, profile: &str) {
        let custom = self
            .config
            .profiles
            .get(profile)
            .map(|s| s.custom_rules.as_slice())
            .unwrap_or(&[]);
        if custom.is_empty() {
            self.compiled_profiles.remove(profile);
        } else {
            self.compiled_profiles.insert(
                profile.to_string(),
                CompiledRules::from_defaults_and_custom(custom),
            );
        }
    }
}

/// Thread-safe native adblock engine with atomic JSON persistence.
pub struct AdblockEngine {
    path: Option<PathBuf>,
    state: RwLock<AdblockState>,
}

impl AdblockEngine {
    /// Canonical config file path `<data_dir>/browser/adblock.json`.
    pub fn default_path(data_dir: &Path) -> PathBuf {
        data_dir.join("browser").join(ADBLOCK_FILE)
    }

    /// Opens or initializes `<data_dir>/browser/adblock.json`.
    pub fn open_in_data_dir(data_dir: &Path) -> Result<Self, AdblockError> {
        Self::open(&data_dir.join("browser"))
    }

    /// Opens or initializes `<dir>/adblock.json`.
    pub fn open(dir: &Path) -> Result<Self, AdblockError> {
        let path = dir.join(ADBLOCK_FILE);
        let config = match std::fs::read(&path) {
            Ok(bytes) => {
                let parsed: AdblockConfigFile = serde_json::from_slice(&bytes).map_err(|err| {
                    AdblockError::Corrupted(format!("{} cannot be read: {err}", path.display()))
                })?;
                if parsed.version != ADBLOCK_SCHEMA_VERSION {
                    return Err(AdblockError::Corrupted(format!(
                        "unsupported adblock config version {}",
                        parsed.version
                    )));
                }
                parsed
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => AdblockConfigFile::default(),
            Err(err) => return Err(err.into()),
        };
        Ok(Self {
            path: Some(path),
            state: RwLock::new(AdblockState::new(config)),
        })
    }

    /// Creates a non-persistent in-memory engine (useful for tests and private profiles).
    pub fn in_memory() -> Self {
        Self {
            path: None,
            state: RwLock::new(AdblockState::new(AdblockConfigFile::default())),
        }
    }

    fn persist_config(&self, config: &AdblockConfigFile) -> Result<(), AdblockError> {
        let Some(path) = self.path.as_ref() else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let bytes = serde_json::to_vec_pretty(config)
            .map_err(|err| AdblockError::Corrupted(err.to_string()))?;
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let staging = path.with_file_name(format!(
            ".{ADBLOCK_FILE}.tmp.{}.{seq}",
            std::process::id()
        ));
        write_durably(path, &staging, &bytes)?;
        Ok(())
    }

    /// Returns whether adblock is enabled for `profile` (enabled by default).
    pub fn is_enabled(&self, profile: &str) -> bool {
        self.state
            .read()
            .config
            .profiles
            .get(profile)
            .map_or(true, |settings| settings.enabled)
    }

    /// Enables or disables adblock for `profile` and persists atomically.
    pub fn set_enabled(&self, profile: &str, enabled: bool) -> Result<(), AdblockError> {
        let mut state = self.state.write();
        let previous = state.config.profiles.get(profile).cloned();
        state
            .config
            .profiles
            .entry(profile.to_string())
            .or_default()
            .enabled = enabled;
        if let Err(err) = self.persist_config(&state.config) {
            match previous {
                Some(prev) => {
                    state.config.profiles.insert(profile.to_string(), prev);
                }
                None => {
                    state.config.profiles.remove(profile);
                }
            }
            return Err(err);
        }
        Ok(())
    }

    /// Adds a per-site exception (pauses adblocking when visiting `host_or_url` or its subdomains).
    pub fn allow_site(&self, profile: &str, host_or_url: &str) -> Result<String, AdblockError> {
        let host = normalize_host(host_or_url)?;
        let mut state = self.state.write();
        let previous = state.config.profiles.get(profile).cloned();
        state
            .config
            .profiles
            .entry(profile.to_string())
            .or_default()
            .site_exceptions
            .insert(host.clone());
        if let Err(err) = self.persist_config(&state.config) {
            match previous {
                Some(prev) => {
                    state.config.profiles.insert(profile.to_string(), prev);
                }
                None => {
                    state.config.profiles.remove(profile);
                }
            }
            return Err(err);
        }
        Ok(host)
    }

    /// Removes a per-site exception for `profile`. Returns `true` if it was present.
    pub fn remove_site_exception(
        &self,
        profile: &str,
        host_or_url: &str,
    ) -> Result<bool, AdblockError> {
        let host = normalize_host(host_or_url)?;
        let mut state = self.state.write();
        let Some(settings) = state.config.profiles.get_mut(profile) else {
            return Ok(false);
        };
        if !settings.site_exceptions.remove(&host) {
            return Ok(false);
        }
        if let Err(err) = self.persist_config(&state.config) {
            if let Some(settings) = state.config.profiles.get_mut(profile) {
                settings.site_exceptions.insert(host);
            }
            return Err(err);
        }
        Ok(true)
    }

    /// Lists per-site exceptions for `profile` (sorted).
    pub fn site_exceptions(&self, profile: &str) -> Vec<String> {
        self.state
            .read()
            .config
            .profiles
            .get(profile)
            .map(|s| s.site_exceptions.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Checks whether `host_or_url` is covered by a per-site exception for `profile`.
    pub fn is_site_allowed(&self, profile: &str, host_or_url: &str) -> bool {
        let Ok(host) = normalize_host(host_or_url) else {
            return false;
        };
        let state = self.state.read();
        let Some(settings) = state.config.profiles.get(profile) else {
            return false;
        };
        settings
            .site_exceptions
            .iter()
            .any(|allowed| host_matches_domain(&host, allowed))
    }

    /// Appends EasyList-style custom rules for `profile`, returning how many active rules parsed.
    pub fn add_custom_rules(&self, profile: &str, rules_text: &str) -> Result<usize, AdblockError> {
        let mut added = Vec::new();
        for line in rules_text.lines() {
            let trimmed = line.trim();
            if parse_easylist_rule(trimmed).is_some() {
                added.push(trimmed.to_string());
            }
        }
        if added.is_empty() {
            return Ok(0);
        }
        let count = added.len();
        let mut state = self.state.write();
        let previous = state.config.profiles.get(profile).cloned();
        state
            .config
            .profiles
            .entry(profile.to_string())
            .or_default()
            .custom_rules
            .extend(added);
        if let Err(err) = self.persist_config(&state.config) {
            match previous {
                Some(prev) => {
                    state.config.profiles.insert(profile.to_string(), prev);
                }
                None => {
                    state.config.profiles.remove(profile);
                }
            }
            return Err(err);
        }
        state.rebuild_profile_rules(profile);
        Ok(count)
    }

    /// Replaces the custom EasyList rules for `profile`.
    pub fn set_custom_rules(&self, profile: &str, rules: Vec<String>) -> Result<(), AdblockError> {
        let mut state = self.state.write();
        let previous = state.config.profiles.get(profile).cloned();
        state
            .config
            .profiles
            .entry(profile.to_string())
            .or_default()
            .custom_rules = rules;
        if let Err(err) = self.persist_config(&state.config) {
            match previous {
                Some(prev) => {
                    state.config.profiles.insert(profile.to_string(), prev);
                }
                None => {
                    state.config.profiles.remove(profile);
                }
            }
            return Err(err);
        }
        state.rebuild_profile_rules(profile);
        Ok(())
    }

    /// Returns persisted custom EasyList rules for `profile`.
    pub fn custom_rules(&self, profile: &str) -> Vec<String> {
        self.state
            .read()
            .config
            .profiles
            .get(profile)
            .map(|s| s.custom_rules.clone())
            .unwrap_or_default()
    }

    /// Evaluates whether a request should be blocked for `profile`.
    pub fn should_block(
        &self,
        profile: &str,
        request_url: &str,
        page_url: Option<&str>,
        resource: ResourceKind,
    ) -> BlockDecision {
        // Never block top-level main-frame navigation.
        if resource == ResourceKind::Document {
            return BlockDecision::Allow;
        }
        let Ok(parsed_req) = url::Url::parse(request_url) else {
            return BlockDecision::Allow;
        };
        if !matches!(parsed_req.scheme(), "http" | "https" | "ws" | "wss") {
            return BlockDecision::Allow;
        }
        let Some(req_host) = parsed_req
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
            .filter(|h| !h.is_empty())
        else {
            return BlockDecision::Allow;
        };

        let page_host = page_url
            .and_then(|u| url::Url::parse(u).ok())
            .and_then(|u| {
                u.host_str()
                    .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
            });

        let state = self.state.read();
        if let Some(settings) = state.config.profiles.get(profile) {
            if !settings.enabled {
                return BlockDecision::Allow;
            }
            if let Some(ref ph) = page_host {
                if settings
                    .site_exceptions
                    .iter()
                    .any(|allowed| host_matches_domain(ph, allowed))
                {
                    return BlockDecision::Allow;
                }
            }
        }

        let is_tp = is_third_party_request(&req_host, page_host.as_deref());
        let req_url_lower = request_url.to_ascii_lowercase();
        let req_path_lower = match parsed_req.query() {
            Some(q) => format!("{}?{}", parsed_req.path(), q).to_ascii_lowercase(),
            None => parsed_req.path().to_ascii_lowercase(),
        };
        let rules = state.rules_for(profile);

        if rules.is_exception(
            &req_host,
            &req_url_lower,
            &req_path_lower,
            is_tp,
            page_host.as_deref(),
            resource,
        ) {
            return BlockDecision::Allow;
        }

        match rules.match_block(
            &req_host,
            &req_url_lower,
            &req_path_lower,
            is_tp,
            page_host.as_deref(),
            resource,
        ) {
            Some(domain) => BlockDecision::Block { domain },
            None => BlockDecision::Allow,
        }
    }

    /// Builds the compact domain snapshot to push to the CEF engine via `Command::AdblockConfig`.
    pub fn engine_snapshot(&self, profile: &str) -> AdblockEngineSnapshot {
        let state = self.state.read();
        let (enabled, allowed_hosts) = match state.config.profiles.get(profile) {
            Some(settings) => (
                settings.enabled,
                settings.site_exceptions.iter().cloned().collect(),
            ),
            None => (true, Vec::new()),
        };
        let rules = state.rules_for(profile);
        let blocked_domains = rules.effective_blocked_domains();
        let exception_domains = rules.effective_exception_domains();
        AdblockEngineSnapshot {
            enabled,
            blocked_domains,
            allowed_hosts,
            exception_domains,
        }
    }

    /// Records a blocked request for `tab_id` and returns the tab's updated total.
    pub fn record_blocked(&self, tab_id: &str, domain: &str) -> u64 {
        let mut state = self.state.write();
        let entry = state
            .tab_counts
            .entry(tab_id.to_string())
            .or_insert_with(|| TabCounter {
                count: 0,
                recent_domains: VecDeque::new(),
            });
        entry.count = entry.count.saturating_add(1);
        if !domain.is_empty() && !entry.recent_domains.iter().any(|d| d == domain) {
            if entry.recent_domains.len() >= MAX_RECENT_BLOCKED_DOMAINS {
                entry.recent_domains.pop_front();
            }
            entry.recent_domains.push_back(domain.to_string());
        }
        entry.count
    }

    /// Returns the total blocked count for `tab_id`.
    pub fn tab_blocked_count(&self, tab_id: &str) -> u64 {
        self.state
            .read()
            .tab_counts
            .get(tab_id)
            .map_or(0, |counter| counter.count)
    }

    /// Returns blocked count and recent unique blocked domains for `tab_id`.
    pub fn tab_stats(&self, tab_id: &str) -> TabBlockStats {
        self.state
            .read()
            .tab_counts
            .get(tab_id)
            .map(|counter| TabBlockStats {
                blocked_count: counter.count,
                recent_domains: counter.recent_domains.iter().cloned().collect(),
            })
            .unwrap_or_default()
    }

    /// Resets per-tab counters (e.g. on top-level navigation).
    pub fn reset_tab(&self, tab_id: &str) {
        self.state.write().tab_counts.remove(tab_id);
    }

    /// Drops tracking for a closed tab.
    pub fn forget_tab(&self, tab_id: &str) {
        self.state.write().tab_counts.remove(tab_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_list_blocks_trackers_by_suffix_and_never_blocks_main_document() {
        let engine = AdblockEngine::in_memory();

        assert_eq!(
            engine.should_block(
                "default",
                "https://securepubads.g.doubleclick.net/tag/js/gpt.js",
                Some("https://news.example.org/article"),
                ResourceKind::Script,
            ),
            BlockDecision::Block {
                domain: "doubleclick.net".into()
            }
        );
        // Lookalike suffix must NOT be blocked.
        assert_eq!(
            engine.should_block(
                "default",
                "https://notdoubleclick.net/app.js",
                Some("https://news.example.org/"),
                ResourceKind::Script,
            ),
            BlockDecision::Allow
        );
        // Main-frame top-level navigation is never blocked.
        assert_eq!(
            engine.should_block(
                "default",
                "https://doubleclick.net/",
                None,
                ResourceKind::Document,
            ),
            BlockDecision::Allow
        );
    }

    #[test]
    fn easylist_parser_handles_exceptions_modifiers_substrings_and_comments() {
        let engine = AdblockEngine::in_memory();
        let added = engine
            .add_custom_rules(
                "default",
                "! Comment line\n\
                 [Adblock Plus 2.0]\n\
                 example.com##.ad-banner\n\
                 ||tracker.example.net^$third-party,script\n\
                 ||banners.example.org^$image\n\
                 /ads/sponsored-*$image\n\
                 @@||allowed.doubleclick.net^\n",
            )
            .unwrap();
        assert_eq!(added, 4);

        // Exception beats default domain blocklist.
        assert_eq!(
            engine.should_block(
                "default",
                "https://allowed.doubleclick.net/pixel.js",
                Some("https://site.test/"),
                ResourceKind::Script,
            ),
            BlockDecision::Allow
        );

        // `$third-party,script` blocks third-party script only.
        assert_eq!(
            engine.should_block(
                "default",
                "https://cdn.tracker.example.net/t.js",
                Some("https://publisher.test/"),
                ResourceKind::Script,
            ),
            BlockDecision::Block {
                domain: "tracker.example.net".into()
            }
        );
        // Same-site (first-party) script is allowed.
        assert_eq!(
            engine.should_block(
                "default",
                "https://cdn.tracker.example.net/t.js",
                Some("https://www.example.net/"),
                ResourceKind::Script,
            ),
            BlockDecision::Allow
        );
        // Third-party image is allowed because rule specifies `$script`.
        assert_eq!(
            engine.should_block(
                "default",
                "https://cdn.tracker.example.net/logo.png",
                Some("https://publisher.test/"),
                ResourceKind::Image,
            ),
            BlockDecision::Allow
        );

        // Substring wildcard with `$image`.
        assert_eq!(
            engine.should_block(
                "default",
                "https://cdn.publisher.test/ads/sponsored-hero.png",
                Some("https://publisher.test/"),
                ResourceKind::Image,
            ),
            BlockDecision::Block {
                domain: "cdn.publisher.test".into()
            }
        );
        assert_eq!(
            engine.should_block(
                "default",
                "https://cdn.publisher.test/ads/sponsored-hero.js",
                Some("https://publisher.test/"),
                ResourceKind::Script,
            ),
            BlockDecision::Allow
        );
    }

    #[test]
    fn per_profile_toggle_site_exceptions_persistence_and_tab_counters_work() {
        let dir = tempfile::tempdir().unwrap();
        let engine = AdblockEngine::open_in_data_dir(dir.path()).unwrap();

        assert!(engine.is_enabled("default"));
        assert_eq!(
            engine.allow_site("default", "https://Trusted.Example.com/page").unwrap(),
            "trusted.example.com"
        );
        assert!(engine.is_site_allowed("default", "sub.trusted.example.com"));

        // Sub-resources on an allowed site pass through.
        assert_eq!(
            engine.should_block(
                "default",
                "https://www.google-analytics.com/g/collect",
                Some("https://sub.trusted.example.com/home"),
                ResourceKind::Xhr,
            ),
            BlockDecision::Allow
        );
        // Other profiles stay unaffected.
        assert_eq!(
            engine.should_block(
                "work",
                "https://www.google-analytics.com/g/collect",
                Some("https://sub.trusted.example.com/home"),
                ResourceKind::Xhr,
            ),
            BlockDecision::Block {
                domain: "google-analytics.com".into()
            }
        );

        engine.set_enabled("work", false).unwrap();
        assert!(!engine.is_enabled("work"));
        assert_eq!(
            engine.should_block(
                "work",
                "https://www.google-analytics.com/g/collect",
                Some("https://news.test/"),
                ResourceKind::Script,
            ),
            BlockDecision::Allow
        );

        // Reopen from disk verifies atomic persistence.
        let reopened = AdblockEngine::open_in_data_dir(dir.path()).unwrap();
        assert!(reopened.is_enabled("default"));
        assert!(!reopened.is_enabled("work"));
        assert_eq!(
            reopened.site_exceptions("default"),
            vec!["trusted.example.com".to_string()]
        );
        let snap = reopened.engine_snapshot("default");
        assert!(snap.enabled);
        assert!(snap.blocked_domains.contains(&"doubleclick.net".to_string()));
        assert_eq!(snap.allowed_hosts, vec!["trusted.example.com".to_string()]);

        assert!(reopened
            .remove_site_exception("default", "trusted.example.com")
            .unwrap());
        assert!(reopened.site_exceptions("default").is_empty());

        // Per-tab blocked counters.
        assert_eq!(reopened.record_blocked("tab-1", "doubleclick.net"), 1);
        assert_eq!(reopened.record_blocked("tab-1", "doubleclick.net"), 2);
        assert_eq!(reopened.record_blocked("tab-1", "taboola.com"), 3);
        let stats = reopened.tab_stats("tab-1");
        assert_eq!(stats.blocked_count, 3);
        assert_eq!(
            stats.recent_domains,
            vec!["doubleclick.net".to_string(), "taboola.com".to_string()]
        );
        reopened.reset_tab("tab-1");
        assert_eq!(reopened.tab_blocked_count("tab-1"), 0);
    }

    #[test]
    fn rejects_unsupported_modifiers_anchors_domain_paths_and_exports_exceptions() {
        let engine = AdblockEngine::in_memory();
        // Unsupported semantic/restrictive modifiers must be rejected rather than turning into
        // unconditional global blocks or allows.
        let added = engine
            .add_custom_rules(
                "default",
                "||example.com^$badfilter\n\
                 @@||example.com^$document\n\
                 @@||example.com^$elemhide\n\
                 @@||example.com^$generichide\n\
                 @@||example.com^$genericblock\n\
                 ||example.com^$popup\n\
                 ||example.com^$csp=script-src 'none'\n\
                 ||example.com^$redirect=noop.js\n\
                 ||example.com^$redirect-rule=noop.js\n\
                 ||example.com^$removeparam=/utm_/\n\
                 ||example.com^$rewrite=abp-resource:blank-js\n\
                 ||example.com^$webrtc\n\
                 ||example.com^$websocket\n\
                 ||example.com^$unknownopt\n",
            )
            .unwrap();
        assert_eq!(added, 0);
        assert_eq!(
            engine.should_block(
                "default",
                "https://example.com/app.js",
                Some("https://site.test/"),
                ResourceKind::Script,
            ),
            BlockDecision::Allow
        );

        // DomainAnchor path_pattern is anchored at index 0 of the path.
        let anchored = engine
            .add_custom_rules(
                "default",
                "||assets.example.org/ads/*\n\
                 @@||googlesyndication.com^\n\
                 @@||allowed.doubleclick.net^\n",
            )
            .unwrap();
        assert_eq!(anchored, 3);
        assert_eq!(
            engine.should_block(
                "default",
                "https://assets.example.org/ads/banner.js",
                Some("https://site.test/"),
                ResourceKind::Script,
            ),
            BlockDecision::Block {
                domain: "assets.example.org".into()
            }
        );
        assert_eq!(
            engine.should_block(
                "default",
                "https://assets.example.org/docs/ads/banner.js",
                Some("https://site.test/"),
                ResourceKind::Script,
            ),
            BlockDecision::Allow
        );

        // Snapshot filters blocked_domains by exception suffix and exports exception_domains.
        let snap = engine.engine_snapshot("default");
        assert!(!snap.blocked_domains.contains(&"googlesyndication.com".to_string()));
        assert!(!snap
            .blocked_domains
            .contains(&"pagead2.googlesyndication.com".to_string()));
        assert!(!snap
            .blocked_domains
            .contains(&"tpc.googlesyndication.com".to_string()));
        assert!(snap
            .exception_domains
            .contains(&"allowed.doubleclick.net".to_string()));
    }

    #[test]
    fn normalize_host_strips_port_from_bracketed_ipv6_and_rejects_malformed() {
        assert_eq!(normalize_host("[::1]:8080").unwrap(), "[::1]");
        assert_eq!(normalize_host("[::1]:8080/api?x=1").unwrap(), "[::1]");
        assert_eq!(
            normalize_host("[2001:DB8::1]:443").unwrap(),
            "[2001:db8::1]"
        );
        assert_eq!(normalize_host("[::1]").unwrap(), "[::1]");
        assert_eq!(normalize_host("http://[::1]:8080/app").unwrap(), "[::1]");

        assert!(normalize_host("[::1").is_err());
        assert!(normalize_host("[]").is_err());
        assert!(normalize_host("[::1]:notaport").is_err());
        assert!(normalize_host("[::1]extra").is_err());
        assert!(normalize_host("[not-an-ipv6]:80").is_err());
    }

    #[test]
    fn easylist_domain_anchor_wildcard_and_query_tails_match_safely() {
        let engine = AdblockEngine::in_memory();
        let added = engine
            .add_custom_rules(
                "default",
                "||ad*.example.com^\n\
                 ||*\n\
                 ||querytarget.example.org^?utm=1\n\
                 ||directquery.example.org?ref=ad\n",
            )
            .unwrap();
        // `||*` is rejected; the other 3 rules compile safely.
        assert_eq!(added, 3);

        // `||ad*.example.com^` blocks matching ad subdomains without truncating to `.ad`.
        assert_eq!(
            engine.should_block(
                "default",
                "https://adserver.example.com/tag.js",
                Some("https://publisher.test/"),
                ResourceKind::Script,
            ),
            BlockDecision::Block {
                domain: "adserver.example.com".into()
            }
        );
        assert_eq!(
            engine.should_block(
                "default",
                "https://news.ad/app.js",
                Some("https://publisher.test/"),
                ResourceKind::Script,
            ),
            BlockDecision::Allow
        );
        assert_eq!(
            engine.should_block(
                "default",
                "https://safe.example.com/app.js",
                Some("https://publisher.test/"),
                ResourceKind::Script,
            ),
            BlockDecision::Allow
        );

        // `||querytarget.example.org^?utm=1` and `||directquery.example.org?ref=ad` align with `/?...`.
        assert_eq!(
            engine.should_block(
                "default",
                "https://querytarget.example.org/?utm=1",
                Some("https://publisher.test/"),
                ResourceKind::Script,
            ),
            BlockDecision::Block {
                domain: "querytarget.example.org".into()
            }
        );
        assert_eq!(
            engine.should_block(
                "default",
                "https://querytarget.example.org?utm=1",
                Some("https://publisher.test/"),
                ResourceKind::Script,
            ),
            BlockDecision::Block {
                domain: "querytarget.example.org".into()
            }
        );
        assert_eq!(
            engine.should_block(
                "default",
                "https://querytarget.example.org/",
                Some("https://publisher.test/"),
                ResourceKind::Script,
            ),
            BlockDecision::Allow
        );
        assert_eq!(
            engine.should_block(
                "default",
                "https://querytarget.example.org/docs?utm=1",
                Some("https://publisher.test/"),
                ResourceKind::Script,
            ),
            BlockDecision::Allow
        );
        assert_eq!(
            engine.should_block(
                "default",
                "https://directquery.example.org/?ref=ad",
                Some("https://publisher.test/"),
                ResourceKind::Image,
            ),
            BlockDecision::Block {
                domain: "directquery.example.org".into()
            }
        );
    }
}
