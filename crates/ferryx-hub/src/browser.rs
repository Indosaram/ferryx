//! Hub browser tool entrypoint and fail-closed URL/egress policy.
//!
//! By default, hub browser actions route through [`crate::browser_bridge`] over the
//! authenticated `ferryx-browser` NDJSON control socket. The legacy Camofox CDP client on port
//! 9333 is used ONLY when `FERRYX_HUB_BROWSER_BACKEND=camofox`.

#[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
#[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
#[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
use serde_json::json;
use serde_json::Value;

use crate::error::{HubError, Result};

const DEFAULT_PORT: u16 = 9333;
const DNS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Active browser backend selected by `FERRYX_HUB_BROWSER_BACKEND`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserBackend {
    /// Authenticated NDJSON control socket to `ferryx-browser` (default).
    FerryxBrowser,
    /// Legacy Camofox CDP HTTP endpoint on port 9333 (`FERRYX_HUB_BROWSER_BACKEND=camofox`).
    Camofox,
}

/// Resolves the browser backend from `FERRYX_HUB_BROWSER_BACKEND`.
pub fn selected_backend() -> BrowserBackend {
    selected_backend_from(
        crate::hub_env::var("FERRYX_HUB_BROWSER_BACKEND")
            .ok()
            .as_deref(),
    )
}

fn selected_backend_from(raw: Option<&str>) -> BrowserBackend {
    match raw.map(str::trim) {
        Some(value) if value.eq_ignore_ascii_case("camofox") => BrowserBackend::Camofox,
        _ => BrowserBackend::FerryxBrowser,
    }
}

pub fn cdp_port() -> u16 {
    crate::hub_env::var("FERRYX_HUB_CDP_PORT")
        .ok()
        .or_else(|| crate::hub_env::var("OMON_BROWSER_CDP_PORT").ok())
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

#[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
fn owned_tabs() -> &'static Mutex<HashSet<String>> {
    static TABS: std::sync::OnceLock<Mutex<HashSet<String>>> = std::sync::OnceLock::new();
    TABS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// An exact `scheme://host:port` loopback origin explicitly allowlisted for navigation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LoopbackOrigin {
    scheme: String,
    host: String,
    port: u16,
}

impl LoopbackOrigin {
    /// Parses a strict `scheme://host:port` loopback origin.
    ///
    /// Refuses entries without an explicit port, with non-http(s) schemes, with userinfo, with
    /// non-empty paths/queries/fragments, or with non-loopback hosts (including IPv4-mapped IPv6).
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let parsed = url::Url::parse(trimmed).map_err(|error| {
            HubError::message(format!(
                "invalid loopback allowlist origin `{raw}`: {error}"
            ))
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(HubError::message(format!(
                "loopback allowlist origin `{raw}` must use http or https"
            )));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(HubError::message(format!(
                "loopback allowlist origin `{raw}` must not include credentials"
            )));
        }
        if parsed.query().is_some()
            || parsed.fragment().is_some()
            || !matches!(parsed.path(), "" | "/")
        {
            return Err(HubError::message(format!(
                "loopback allowlist origin `{raw}` must be an exact scheme://host:port origin"
            )));
        }
        let port = parsed.port().ok_or_else(|| {
            HubError::message(format!(
                "loopback allowlist origin `{raw}` must specify an explicit port"
            ))
        })?;
        let host = match parsed.host() {
            Some(url::Host::Domain(domain)) if domain == "localhost" => "localhost".to_owned(),
            Some(url::Host::Ipv4(addr)) if addr.is_loopback() => addr.to_string(),
            Some(url::Host::Ipv6(addr))
                if addr.is_loopback() && addr.to_ipv4_mapped().is_none() =>
            {
                format!("[{addr}]")
            }
            _ => {
                return Err(HubError::message(format!(
                    "loopback allowlist origin `{raw}` must name a loopback host (localhost, 127.0.0.0/8, or [::1])"
                )));
            }
        };
        Ok(Self {
            scheme: parsed.scheme().to_owned(),
            host,
            port,
        })
    }

    fn matches(&self, parsed: &url::Url) -> bool {
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return false;
        }
        if parsed.scheme() != self.scheme {
            return false;
        }
        let Some(port) = parsed.port_or_known_default() else {
            return false;
        };
        if port != self.port {
            return false;
        }
        let Some(host) = normalized_exact_host(parsed) else {
            return false;
        };
        host == self.host
    }
}

/// Fail-closed URL/egress policy for hub browser navigation.
#[derive(Debug, Clone, Default)]
pub struct UrlPolicy {
    loopback_allowlist: Vec<LoopbackOrigin>,
}

impl UrlPolicy {
    /// Builds a policy from raw `scheme://host:port` entries, ignoring malformed entries
    /// (fail-closed: malformed entries never grant access).
    pub fn from_entries<I, S>(entries: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut loopback_allowlist = Vec::new();
        for entry in entries {
            let trimmed = entry.as_ref().trim();
            if trimmed.is_empty() {
                continue;
            }
            match LoopbackOrigin::parse(trimmed) {
                Ok(origin) => {
                    if !loopback_allowlist.contains(&origin) {
                        loopback_allowlist.push(origin);
                    }
                }
                Err(error) => {
                    tracing::warn!(entry = trimmed, %error, "ignoring invalid loopback allowlist entry");
                }
            }
        }
        Self { loopback_allowlist }
    }

    /// Loads exact loopback allowlist entries from `FERRYX_HUB_BROWSER_LOOPBACK_ORIGINS` and
    /// `browser.loopback_allowlist` in `FERRYX_HUB_CONFIG` (when set).
    pub fn from_env_and_config() -> Self {
        let mut raw_entries = Vec::new();
        if let Ok(env_raw) = crate::hub_env::var("FERRYX_HUB_BROWSER_LOOPBACK_ORIGINS") {
            for part in env_raw.split(|c: char| c == ',' || c.is_whitespace()) {
                let trimmed = part.trim();
                if !trimmed.is_empty() {
                    raw_entries.push(trimmed.to_owned());
                }
            }
        }
        if let Ok(config_path) = crate::hub_env::var("FERRYX_HUB_CONFIG") {
            if let Ok(config) = crate::config::HubConfig::from_file(Path::new(&config_path)) {
                raw_entries.extend(config.browser.loopback_allowlist);
            }
        }
        Self::from_entries(raw_entries)
    }

    /// Whether `parsed` matches an explicitly allowlisted loopback origin.
    pub fn allows_loopback(&self, parsed: &url::Url) -> bool {
        self.loopback_allowlist
            .iter()
            .any(|origin| origin.matches(parsed))
    }
}

/// Async DNS resolver abstraction for deterministic DNS-rebinding tests.
#[async_trait]
pub trait DnsResolver: Send + Sync {
    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<IpAddr>>;
}

/// Production DNS resolver backed by `tokio::net::lookup_host` with a bounded timeout.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemDnsResolver;

#[async_trait]
impl DnsResolver for SystemDnsResolver {
    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<IpAddr>> {
        let addrs = tokio::time::timeout(DNS_LOOKUP_TIMEOUT, tokio::net::lookup_host((host, port)))
            .await
            .map_err(|_| HubError::message(format!("DNS lookup timed out for `{host}`")))?
            .map_err(|error| {
                HubError::message(format!("DNS lookup failed for `{host}`: {error}"))
            })?;
        let ips: Vec<IpAddr> = addrs.map(|addr| addr.ip()).collect();
        if ips.is_empty() {
            return Err(HubError::message(format!(
                "DNS lookup returned no addresses for `{host}`"
            )));
        }
        Ok(ips)
    }
}

/// Syntactic check result prior to DNS resolution.
struct SyntacticCheck {
    serialized: String,
    dns_target: Option<(String, u16)>,
}

fn validate_url_syntactic(raw: &str, policy: &UrlPolicy) -> Result<SyntacticCheck> {
    let parsed = url::Url::parse(raw)
        .map_err(|error| HubError::message(format!("invalid URL: {raw}: {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(HubError::message(
            "browser navigation only supports http and https URLs",
        ));
    }
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| HubError::message("browser navigation requires a valid port"))?;

    match parsed.host() {
        Some(url::Host::Domain(domain)) => {
            let bare = domain.trim_end_matches('.');
            if is_metadata_domain(bare) {
                return Err(HubError::message(
                    "browser navigation refuses cloud metadata hosts",
                ));
            }
            // Exact `localhost` (no trailing dot) allowed ONLY when explicitly allowlisted.
            if domain == "localhost" && policy.allows_loopback(&parsed) {
                return Ok(SyntacticCheck {
                    serialized: parsed.as_str().to_owned(),
                    dns_target: None,
                });
            }
            if is_loopback_domain(bare) {
                return Err(HubError::message(
                    "browser navigation refuses loopback and private hosts",
                ));
            }
            Ok(SyntacticCheck {
                serialized: parsed.as_str().to_owned(),
                dns_target: Some((domain.to_owned(), port)),
            })
        }
        Some(url::Host::Ipv4(addr)) => {
            if addr.is_loopback() && policy.allows_loopback(&parsed) {
                return Ok(SyntacticCheck {
                    serialized: parsed.as_str().to_owned(),
                    dns_target: None,
                });
            }
            if is_blocked_ipv4(addr) {
                return Err(HubError::message(
                    "browser navigation refuses loopback and private hosts",
                ));
            }
            Ok(SyntacticCheck {
                serialized: parsed.as_str().to_owned(),
                dns_target: None,
            })
        }
        Some(url::Host::Ipv6(addr)) => {
            // Never allow IPv4-mapped or IPv4-compatible IPv6 addresses, even via allowlist.
            if is_ipv4_embedded_ipv6(addr) {
                return Err(HubError::message(
                    "browser navigation refuses IPv4-mapped IPv6 hosts",
                ));
            }
            if addr.is_loopback() && policy.allows_loopback(&parsed) {
                return Ok(SyntacticCheck {
                    serialized: parsed.as_str().to_owned(),
                    dns_target: None,
                });
            }
            if is_blocked_ipv6(addr) {
                return Err(HubError::message(
                    "browser navigation refuses loopback and private hosts",
                ));
            }
            Ok(SyntacticCheck {
                serialized: parsed.as_str().to_owned(),
                dns_target: None,
            })
        }
        None => Err(HubError::message(
            "browser navigation refuses URLs without a host",
        )),
    }
}

/// Parses `raw` with the WHATWG URL parser and validates it against the default fail-closed
/// SSRF/loopback policy (no loopback origins allowlisted, syntactic + IP-literal checks).
pub fn public_http_url(raw: &str) -> Result<String> {
    validate_url_with_policy(raw, &UrlPolicy::default())
}

/// Validates `raw` syntactically against `policy` (without performing network DNS resolution).
pub fn validate_url_with_policy(raw: &str, policy: &UrlPolicy) -> Result<String> {
    validate_url_syntactic(raw, policy).map(|checked| checked.serialized)
}

/// Full fail-closed navigation validation: syntactic + IP-literal + loopback allowlist + DNS
/// resolution guard (refusing any non-allowlisted host that resolves to a blocked IP).
pub async fn validate_navigation_url(
    raw: &str,
    policy: &UrlPolicy,
    resolver: &dyn DnsResolver,
) -> Result<String> {
    let checked = validate_url_syntactic(raw, policy)?;
    if let Some((host, port)) = checked.dns_target {
        let ips = resolver.resolve(&host, port).await?;
        if ips.is_empty() {
            return Err(HubError::message(format!(
                "DNS lookup returned no addresses for `{host}`"
            )));
        }
        for ip in ips {
            if is_blocked_ip(ip) {
                return Err(HubError::message(format!(
                    "browser navigation refused: `{host}` resolved to blocked IP `{ip}`"
                )));
            }
        }
    }
    Ok(checked.serialized)
}

fn normalized_exact_host(parsed: &url::Url) -> Option<String> {
    match parsed.host()? {
        url::Host::Domain(domain) => Some(domain.to_owned()),
        url::Host::Ipv4(addr) => Some(addr.to_string()),
        url::Host::Ipv6(addr) => Some(format!("[{addr}]")),
    }
}

fn is_loopback_domain(bare: &str) -> bool {
    bare == "localhost" || bare.ends_with(".localhost")
}

fn is_metadata_domain(bare: &str) -> bool {
    bare == "metadata.google.internal"
        || bare.ends_with(".metadata.google.internal")
        || bare == "metadata.goog"
        || bare.ends_with(".metadata.goog")
}

/// Returns `true` if `ip` belongs to any blocked range (loopback, RFC1918, CGNAT, link-local,
/// ULA, unspecified, broadcast, multicast, documentation, reserved, or IPv4-mapped IPv6).
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

fn is_blocked_ipv4(addr: Ipv4Addr) -> bool {
    let [a, b, _, _] = addr.octets();
    let is_cgnat = a == 100 && (b & 0b1100_0000) == 64; // 100.64.0.0/10
    let is_this_network = a == 0; // 0.0.0.0/8
    let is_benchmarking = a == 198 && (b & 0xfe) == 18; // 198.18.0.0/15
    let is_reserved = a >= 240; // 240.0.0.0/4 (includes broadcast)
    addr.is_loopback()
        || addr.is_private()
        || is_cgnat
        || addr.is_link_local()
        || addr.is_unspecified()
        || is_this_network
        || addr.is_broadcast()
        || addr.is_multicast()
        || addr.is_documentation()
        || is_benchmarking
        || is_reserved
}

fn is_ipv4_embedded_ipv6(addr: Ipv6Addr) -> bool {
    if addr.to_ipv4_mapped().is_some() {
        return true;
    }
    let segs = addr.segments();
    // IPv4-compatible IPv6 (::a.b.c.d) excluding :: and ::1
    let is_v4_compat =
        segs[0..6] == [0, 0, 0, 0, 0, 0] && !addr.is_unspecified() && !addr.is_loopback();
    // NAT64 well-known prefix 64:ff9b::/96 and local-use 64:ff9b:1::/48
    let is_nat64 = segs[0] == 0x0064 && segs[1] == 0xff9b;
    is_v4_compat || is_nat64
}

fn is_blocked_ipv6(addr: Ipv6Addr) -> bool {
    addr.is_loopback()
        || addr.is_unspecified()
        || addr.is_unique_local()
        || addr.is_unicast_link_local()
        || addr.is_multicast()
        || is_ipv4_embedded_ipv6(addr)
}

/// Runs one browser action against the legacy Camofox CDP HTTP endpoint on `port`.
pub async fn execute_at(port: u16, args: &Value) -> Result<Value> {
    #[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
    {
        execute_cdp(port, args).await
    }
    #[cfg(not(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice")))]
    {
        let _ = (port, args);
        Err(HubError::message(
            "browser CDP client needs hub-slack, hub-discord, or hub-voice",
        ))
    }
}

#[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
async fn execute_cdp(port: u16, args: &Value) -> Result<Value> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| HubError::message("missing 'action'"))?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|error| HubError::message(error.to_string()))?;
    let list_url = format!("http://127.0.0.1:{port}/json/list");
    let resp =
        client.get(&list_url).send().await.map_err(|error| {
            HubError::message(format!("CDP not reachable on port {port}: {error}"))
        })?;
    if !resp.status().is_success() {
        return Err(HubError::message(format!(
            "CDP returned {} for page listing",
            resp.status()
        )));
    }
    let pages: Value = resp
        .json()
        .await
        .map_err(|error| HubError::message(format!("invalid CDP response: {error}")))?;
    match action {
        "snapshot" => {
            let listed = pages.as_array().cloned().unwrap_or_default();
            let mut owned = owned_tabs()
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            {
                let live: HashSet<&str> = listed
                    .iter()
                    .filter_map(|page| page.get("id").and_then(Value::as_str))
                    .collect();
                owned.retain(|id| live.contains(id.as_str()));
            }
            let mine: Vec<Value> = listed
                .into_iter()
                .filter(|page| {
                    page.get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| owned.contains(id))
                })
                .collect();
            let count = mine.len();
            Ok(json!({"cdp_port": port, "active_pages_count": count, "pages": mine}))
        }
        "navigate" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| HubError::message("missing 'url'"))?;
            let policy = UrlPolicy::from_env_and_config();
            let url = validate_navigation_url(url, &policy, &SystemDnsResolver).await?;
            let open = format!(
                "http://127.0.0.1:{port}/json/new?{}",
                urlencoding_query(&url)
            );
            let opened =
                client.put(&open).send().await.map_err(|error| {
                    HubError::message(format!("failed to open new tab: {error}"))
                })?;
            if !opened.status().is_success() {
                return Err(HubError::message(format!(
                    "CDP returned {} while opening a tab",
                    opened.status()
                )));
            }
            let tab: Value = opened
                .json()
                .await
                .map_err(|error| HubError::message(format!("invalid CDP tab response: {error}")))?;
            let Some(tab_id) = tab.get("id").and_then(Value::as_str).map(str::to_owned) else {
                return Err(HubError::message(
                    "CDP did not return a tab id, so the final URL cannot be verified",
                ));
            };
            if let Some(final_url) = tab
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())
            {
                validate_navigation_url(final_url, &policy, &SystemDnsResolver).await?;
            }
            owned_tabs()
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(tab_id);
            Ok(json!({"status": "navigated", "url": url, "tab": tab}))
        }
        "eval" | "screenshot" | "upload" => Err(HubError::message(format!(
            "browser action `{action}` requires a CDP WebSocket session and is not configured"
        ))),
        other => Err(HubError::message(format!(
            "unknown browser action: {other}"
        ))),
    }
}

/// Runs one browser action: routes through `ferryx-browser` NDJSON bridge by default, or legacy
/// Camofox CDP on port 9333 ONLY when `FERRYX_HUB_BROWSER_BACKEND=camofox`.
pub async fn execute(args: &Value) -> Result<Value> {
    match selected_backend() {
        BrowserBackend::FerryxBrowser => crate::browser_bridge::execute(args).await,
        BrowserBackend::Camofox => execute_at(cdp_port(), args).await,
    }
}

#[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
fn urlencoding_query(url: &str) -> String {
    let mut out = String::new();
    for byte in url.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockResolver {
        ips: Vec<IpAddr>,
    }

    #[async_trait]
    impl DnsResolver for MockResolver {
        async fn resolve(&self, _host: &str, _port: u16) -> Result<Vec<IpAddr>> {
            Ok(self.ips.clone())
        }
    }

    #[test]
    fn backend_defaults_to_ferryx_browser_and_uses_camofox_only_when_explicit() {
        assert_eq!(selected_backend_from(None), BrowserBackend::FerryxBrowser);
        assert_eq!(
            selected_backend_from(Some("")),
            BrowserBackend::FerryxBrowser
        );
        assert_eq!(
            selected_backend_from(Some("ferryx-browser")),
            BrowserBackend::FerryxBrowser
        );
        assert_eq!(
            selected_backend_from(Some("camofox")),
            BrowserBackend::Camofox
        );
        assert_eq!(
            selected_backend_from(Some("  CaMoFoX  ")),
            BrowserBackend::Camofox
        );
    }

    #[test]
    fn private_hosts_are_refused_and_public_https_is_kept() {
        assert!(public_http_url("http://127.0.0.1/secret").is_err());
        assert!(public_http_url("http://127.0.0.1:8080").is_err());
        assert!(public_http_url("https://localhost/x").is_err());
        assert!(public_http_url("https://10.1.2.3/x").is_err());
        assert!(public_http_url("https://192.168.1.9/x").is_err());
        assert!(public_http_url("http://100.64.0.1/").is_err());
        assert!(public_http_url("http://100.127.255.254/").is_err());
        assert!(public_http_url("file:///etc/passwd").is_err());
        assert_eq!(
            public_http_url("https://example.com/watch").unwrap(),
            "https://example.com/watch"
        );
        // 100.63.255.255 and 100.128.0.1 are outside CGNAT (100.64.0.0/10).
        assert!(public_http_url("http://100.63.255.255/").is_ok());
        assert!(public_http_url("http://100.128.0.1/").is_ok());
    }

    // Every form below names an internal/blocked host under the WHATWG parser.
    #[test]
    fn whatwg_host_forms_of_internal_addresses_are_refused() {
        for raw in [
            "http://127.0.0.1\\@evil.com/",
            "http:\\\\127.0.0.1\\admin",
            "http://user:pass@127.0.0.1/",
            "http://2130706433/",
            "http://0x7f.1/",
            "http://127.1/",
            "http://0177.0.0.1/",
            "http://%31%32%37.0.0.1/",
            "http://127.0.0.1./",
            "  http://127.0.0.1/",
            "http://0.0.0.0/",
            "http://0.1.2.3/",
            "http://172.16.0.1/",
            "http://100.64.0.1/",
            "http://169.254.169.254/latest/meta-data",
            "http://255.255.255.255/",
            "http://LOCALHOST/",
            "http://localhost./",
            "http://app.localhost/",
            "http://metadata.google.internal/",
            "http://sub.metadata.google.internal/",
            "http://[::1]/",
            "http://[::]/",
            "http://[fc00::1]/",
            "http://[fd12:3456::1]/",
            "http://[fe80::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://[::ffff:7f00:1]/",
            "http://[::ffff:8.8.8.8]/",
            "http://[64:ff9b::127.0.0.1]/",
        ] {
            assert!(public_http_url(raw).is_err(), "{raw} must be refused");
        }
    }

    #[test]
    fn loopback_allowlist_requires_exact_scheme_host_port_match() {
        let policy = UrlPolicy::from_entries([
            "http://localhost:3000",
            // Malformed or non-loopback entries must be ignored (fail-closed).
            "http://localhost",
            "http://10.0.0.1:8080",
            "http://[::ffff:127.0.0.1]:3000",
            "http://169.254.169.254:80",
            "http://localhost:4000/subpath",
        ]);

        assert_eq!(
            validate_url_with_policy("http://localhost:3000/app?x=1", &policy).unwrap(),
            "http://localhost:3000/app?x=1"
        );
        // Must refuse different port, scheme, host alias, trailing dot, credentials, or IPv4-mapped.
        for refused in [
            "http://localhost:3001/",
            "https://localhost:3000/",
            "http://127.0.0.1:3000/",
            "http://127.0.0.1:8080/",
            "http://[::1]:3000/",
            "http://localhost.:3000/",
            "http://user@localhost:3000/",
            "http://[::ffff:127.0.0.1]:3000/",
            "http://10.0.0.1:8080/",
            "http://169.254.169.254:80/",
            "http://localhost:4000/",
        ] {
            assert!(
                validate_url_with_policy(refused, &policy).is_err(),
                "{refused} must be refused"
            );
        }
    }

    #[tokio::test]
    async fn dns_rebinding_guard_blocks_domains_resolving_to_private_or_loopback_ips() {
        let policy = UrlPolicy::default();

        // Public IP passes
        let public = MockResolver {
            ips: vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
        };
        assert_eq!(
            validate_navigation_url("https://example.com/ok", &policy, &public)
                .await
                .unwrap(),
            "https://example.com/ok"
        );

        // Any blocked IP in the DNS answer set fails closed
        for bad_ip in [
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V6("fe80::1".parse().unwrap()),
            IpAddr::V6("fc00::1".parse().unwrap()),
            IpAddr::V6("::ffff:127.0.0.1".parse().unwrap()),
            IpAddr::V6("::ffff:169.254.169.254".parse().unwrap()),
        ] {
            let mixed = MockResolver {
                ips: vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), bad_ip],
            };
            let err = validate_navigation_url("https://rebind.example/", &policy, &mixed)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("blocked IP"),
                "expected DNS rebinding block for {bad_ip}, got: {err}"
            );
        }
    }

    #[test]
    fn hub_config_deserializes_browser_loopback_allowlist() {
        let dir = crate::test_dirs::ShortDir::new("brcfg");
        let cfg_path = dir.join("hub.json");
        std::fs::write(
            &cfg_path,
            r#"{"browser":{"loopback_allowlist":["http://localhost:3000"]}}"#,
        )
        .unwrap();
        let cfg = crate::config::HubConfig::from_file(&cfg_path).unwrap();
        assert_eq!(
            cfg.browser.loopback_allowlist,
            vec!["http://localhost:3000"]
        );
    }

    #[test]
    fn public_url_is_returned_in_parsed_form() {
        assert_eq!(
            public_http_url("HTTPS://Example.COM/a b").unwrap(),
            "https://example.com/a%20b"
        );
        // The backslash ends the host under WHATWG, so this opens example.com.
        assert_eq!(
            public_http_url("http://example.com\\@127.0.0.1/").unwrap(),
            "http://example.com/@127.0.0.1/"
        );
    }

    #[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
    #[tokio::test]
    async fn navigate_opens_a_cdp_tab_and_snapshot_lists_only_that_tab() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let pages = std::sync::Arc::new(Mutex::new(Vec::<Value>::new()));
        let recorded = pages.clone();
        let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let recorded = recorded.clone();
            async move {
                let path = request.uri().path().to_owned();
                let query = request.uri().query().unwrap_or("").to_owned();
                if path == "/json/list" {
                    let body = serde_json::to_string(&*recorded.lock().unwrap()).unwrap();
                    return axum::response::Response::builder()
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(body))
                        .unwrap();
                }
                if path == "/json/new" {
                    let url = urlencoding_decode(&query);
                    let tab = json!({"id": "tab-1", "url": url, "title": "watch"});
                    recorded.lock().unwrap().push(tab.clone());
                    return axum::response::Response::builder()
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(tab.to_string()))
                        .unwrap();
                }
                axum::response::Response::builder()
                    .status(404)
                    .body(axum::body::Body::from("missing"))
                    .unwrap()
            }
        });
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        owned_tabs().lock().unwrap().clear();
        let opened = execute_at(
            port,
            &json!({"action": "navigate", "url": "https://example.com/watch"}),
        )
        .await
        .unwrap();
        assert_eq!(opened["status"], "navigated");
        assert_eq!(opened["tab"]["id"], "tab-1");
        let snap = execute_at(port, &json!({"action": "snapshot"}))
            .await
            .unwrap();
        assert_eq!(snap["active_pages_count"], 1);
        assert_eq!(snap["pages"][0]["url"], "https://example.com/watch");
        let eval = execute_at(port, &json!({"action": "eval", "script": "1"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(eval.contains("CDP WebSocket session"));
        let blocked = execute_at(
            port,
            &json!({"action": "navigate", "url": "http://127.0.0.1/admin"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(blocked.contains("private"));

        // A tab that is no longer listed is dropped from the owned set.
        pages.lock().unwrap().clear();
        let snap = execute_at(port, &json!({"action": "snapshot"}))
            .await
            .unwrap();
        assert_eq!(snap["active_pages_count"], 0);
        assert!(!owned_tabs().lock().unwrap().contains("tab-1"));
    }

    #[cfg(any(feature = "hub-slack", feature = "hub-discord", feature = "hub-voice"))]
    fn urlencoding_decode(query: &str) -> String {
        let bytes = query.as_bytes();
        let mut out = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'%' if index + 2 < bytes.len() => {
                    let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("00");
                    out.push(u8::from_str_radix(hex, 16).unwrap_or(b'?'));
                    index += 3;
                }
                other => {
                    out.push(other);
                    index += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }
}
