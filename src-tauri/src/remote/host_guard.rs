//! Outermost pre-CORS HTTP `Host` header DNS-rebinding guard.
//!
//! Runs before `CorsLayer`, authentication middleware, and all merged sub-routers
//! (`remote_desktop`, `web_login`, `attach_router`, `/api/v1/health`, and WebSocket
//! upgrade routes) so spoofed or malformed `Host` headers are rejected with HTTP
//! `403 Forbidden` before any application logic executes.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use crate::remote::state::{RemoteGatewayState, DEFAULT_RELAY_URL};

/// Explicit reason a request's `Host` header was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostRejection {
    Missing,
    Empty,
    Duplicate,
    InvalidUtf8,
    ContainsWhitespace,
    ContainsUserinfo,
    InvalidSyntax,
    InvalidBracketedIpv6,
    InvalidPort,
    DisallowedHost(String),
}

impl HostRejection {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Missing => "host_missing",
            Self::Empty => "host_empty",
            Self::Duplicate => "host_duplicate",
            Self::InvalidUtf8 => "host_invalid_utf8",
            Self::ContainsWhitespace => "host_contains_whitespace",
            Self::ContainsUserinfo => "host_contains_userinfo",
            Self::InvalidSyntax => "host_invalid_syntax",
            Self::InvalidBracketedIpv6 => "host_invalid_ipv6",
            Self::InvalidPort => "host_invalid_port",
            Self::DisallowedHost(_) => "host_not_allowed",
        }
    }
}

impl std::fmt::Display for HostRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => write!(f, "missing Host header"),
            Self::Empty => write!(f, "empty Host header"),
            Self::Duplicate => write!(f, "duplicate Host header"),
            Self::InvalidUtf8 => write!(f, "Host header is not valid UTF-8"),
            Self::ContainsWhitespace => write!(f, "Host header contains whitespace"),
            Self::ContainsUserinfo => write!(f, "Host header contains userinfo '@'"),
            Self::InvalidSyntax => write!(f, "Host header has invalid syntax"),
            Self::InvalidBracketedIpv6 => write!(f, "Host header has invalid bracketed IPv6"),
            Self::InvalidPort => write!(f, "Host header has invalid port"),
            Self::DisallowedHost(host) => write!(f, "Host '{host}' is not allowed"),
        }
    }
}

/// Allowlist policy evaluated by [`validate_host_header`].
///
/// Loopback addresses (`127.0.0.0/8`, `::1`) and `localhost` are always allowed.
#[derive(Debug, Clone, Default)]
pub struct AllowedHostPolicy {
    pub literal_ips: Vec<IpAddr>,
    pub exact_hosts: Vec<String>,
    /// Domain suffixes compared with strict dot-boundary matching.
    ///
    /// Storing `"ts.net"` matches `"macbook.tailnet.ts.net"` and `"host.ts.net"`,
    /// never `"evil-ts.net"` or bare `"ts.net"`.
    pub domain_suffixes: Vec<String>,
}

impl AllowedHostPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_literal_ip(mut self, ip: IpAddr) -> Self {
        if !self.literal_ips.contains(&ip) {
            self.literal_ips.push(ip);
        }
        self
    }

    pub fn with_exact_host(mut self, host: impl AsRef<str>) -> Self {
        if let Some(norm) = normalize_policy_host(host.as_ref()) {
            if !self.exact_hosts.contains(&norm) {
                self.exact_hosts.push(norm);
            }
        }
        self
    }

    pub fn with_domain_suffix(mut self, suffix: impl AsRef<str>) -> Self {
        let trimmed = suffix
            .as_ref()
            .trim()
            .trim_start_matches('.')
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if !trimmed.is_empty() && !self.domain_suffixes.contains(&trimmed) {
            self.domain_suffixes.push(trimmed);
        }
        self
    }

    /// Build the live host allowlist from [`RemoteGatewayState`].
    ///
    /// Includes:
    /// - Implicit `localhost`, `127.0.0.0/8`, `::1`
    /// - Specific (non-unspecified) bind IP from `state.bound_address`
    /// - Origins published in `state.published_origins`
    /// - Default and configured relay hostnames
    /// - Saved paired-host origins in `state.cors_saved_host_origins`
    /// - Tailscale MagicDNS suffix (`ts.net`, strict dot-boundary match)
    pub fn from_gateway_state(state: &RemoteGatewayState) -> Self {
        let mut policy = Self::new().with_domain_suffix("ts.net");

        if let Some(bound) = state.bound_address.read().as_deref() {
            policy.register_addr_or_host(bound);
        }

        for published in state.published_origins.read().iter() {
            policy.register_url_host(&published.origin);
        }

        policy.register_url_host(DEFAULT_RELAY_URL);
        if let Some(relay_url) = state.config.read().relay_url.as_deref() {
            policy.register_url_host(relay_url);
        }

        for saved in state.cors_saved_host_origins.read().iter() {
            policy.register_url_host(saved);
        }

        policy
    }

    fn register_addr_or_host(&mut self, value: &str) {
        if let Ok(sock) = value.parse::<SocketAddr>() {
            let ip = sock.ip();
            if !ip.is_unspecified() && !self.literal_ips.contains(&ip) {
                self.literal_ips.push(ip);
            }
            return;
        }
        if let Ok(ip) = value.parse::<IpAddr>() {
            if !ip.is_unspecified() && !self.literal_ips.contains(&ip) {
                self.literal_ips.push(ip);
            }
            return;
        }
        self.register_url_host(value);
    }

    fn register_url_host(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        // Extract host from a URL like `https://relay.example.com:8443/path`
        // or a bare host/authority like `macbook.tailnet.ts.net:4100`.
        let without_scheme = trimmed
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(trimmed);
        let authority = without_scheme
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("");
        if let Ok(parsed) = parse_host_value(authority) {
            if let Ok(ip) = parsed.parse::<IpAddr>() {
                if !ip.is_unspecified() && !self.literal_ips.contains(&ip) {
                    self.literal_ips.push(ip);
                }
            } else if !self.exact_hosts.contains(&parsed) {
                self.exact_hosts.push(parsed);
            }
        }
    }
}

fn normalize_policy_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    let stripped = lowered.strip_suffix('.').unwrap_or(&lowered);
    if stripped.is_empty() {
        return None;
    }
    Some(stripped.to_owned())
}

/// Validates the HTTP `Host` header against `allowed_hosts`.
///
/// Enforces:
/// - Exactly one `Host` header present, valid UTF-8, non-empty.
/// - No whitespace anywhere in the header value.
/// - No userinfo (`@`) or path/query/fragment delimiters (`/`, `\`, `?`, `#`).
/// - Strict bracketed IPv6 parsing (`[::1]:port`) and valid port (`1..=65535`).
/// - ASCII lowercasing and optional single trailing dot stripping (`localhost.` -> `localhost`).
/// - Strict dot-boundary suffix matching for configured domains (`foo.ts.net` != `evil-ts.net`).
pub fn validate_host_header(
    headers: &HeaderMap,
    allowed_hosts: &AllowedHostPolicy,
) -> Result<(), HostRejection> {
    let mut values = headers.get_all(header::HOST).iter();
    let first = values.next().ok_or(HostRejection::Missing)?;
    if values.next().is_some() {
        return Err(HostRejection::Duplicate);
    }
    let raw = first.to_str().map_err(|_| HostRejection::InvalidUtf8)?;
    let normalized = parse_host_value(raw)?;

    if normalized == "localhost" {
        return Ok(());
    }

    if let Ok(ip) = normalized.parse::<IpAddr>() {
        if ip.is_loopback() || allowed_hosts.literal_ips.contains(&ip) {
            return Ok(());
        }
        return Err(HostRejection::DisallowedHost(normalized));
    }

    if allowed_hosts.exact_hosts.iter().any(|h| h == &normalized) {
        return Ok(());
    }

    if allowed_hosts
        .domain_suffixes
        .iter()
        .any(|suffix| matches_domain_suffix(&normalized, suffix))
    {
        return Ok(());
    }

    Err(HostRejection::DisallowedHost(normalized))
}

fn parse_host_value(raw: &str) -> Result<String, HostRejection> {
    if raw.is_empty() {
        return Err(HostRejection::Empty);
    }
    if raw.chars().any(char::is_whitespace) {
        return Err(HostRejection::ContainsWhitespace);
    }
    if raw.contains('@') {
        return Err(HostRejection::ContainsUserinfo);
    }
    if raw.contains(['/', '\\', '?', '#']) {
        return Err(HostRejection::InvalidSyntax);
    }

    if let Some(after_open) = raw.strip_prefix('[') {
        let Some((ip_str, rest)) = after_open.split_once(']') else {
            return Err(HostRejection::InvalidBracketedIpv6);
        };
        let ipv6: Ipv6Addr = ip_str
            .parse()
            .map_err(|_| HostRejection::InvalidBracketedIpv6)?;
        if !rest.is_empty() {
            let port_str = rest
                .strip_prefix(':')
                .ok_or(HostRejection::InvalidBracketedIpv6)?;
            validate_port(port_str)?;
        }
        return Ok(ipv6.to_string());
    }

    if raw.contains(['[', ']']) {
        return Err(HostRejection::InvalidBracketedIpv6);
    }

    let host_part = match raw.split_once(':') {
        Some((host, port_str)) => {
            if port_str.contains(':') {
                // Reject unbracketed IPv6 or extra colons.
                return Err(HostRejection::InvalidSyntax);
            }
            validate_port(port_str)?;
            host
        }
        None => raw,
    };

    if host_part.is_empty() {
        return Err(HostRejection::Empty);
    }

    let lowered = host_part.to_ascii_lowercase();
    let stripped = lowered.strip_suffix('.').unwrap_or(&lowered);
    if stripped.is_empty() || stripped.ends_with('.') {
        return Err(HostRejection::InvalidSyntax);
    }
    Ok(stripped.to_owned())
}

fn validate_port(port_str: &str) -> Result<u16, HostRejection> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(HostRejection::InvalidPort);
    }
    let port: u16 = port_str.parse().map_err(|_| HostRejection::InvalidPort)?;
    if port == 0 {
        return Err(HostRejection::InvalidPort);
    }
    Ok(port)
}

/// Strict dot-boundary suffix match.
///
/// `suffix` must already be lowercase with no leading/trailing dot (e.g. `"ts.net"`).
/// Returns `true` for `"macbook.tailnet.ts.net"` and `"host.ts.net"`.
/// Returns `false` for `"evil-ts.net"`, `"ts.net"`, and `".ts.net"`.
fn matches_domain_suffix(host: &str, suffix: &str) -> bool {
    if suffix.is_empty() || host.len() <= suffix.len() {
        return false;
    }
    let boundary = host.len() - suffix.len() - 1;
    host.ends_with(suffix) && host.as_bytes()[boundary] == b'.' && boundary > 0
}

#[derive(Serialize)]
struct HostGuardErrorBody<'a> {
    error: &'a str,
    code: &'a str,
    message: String,
}

fn rejection_response(reason: HostRejection) -> Response {
    let body = HostGuardErrorBody {
        error: "forbidden",
        code: reason.code(),
        message: reason.to_string(),
    };
    (StatusCode::FORBIDDEN, Json(body)).into_response()
}

/// Outermost Axum middleware rejecting spoofed or malformed `Host` headers.
pub async fn host_guard_layer(
    State(state): State<Arc<RemoteGatewayState>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let policy = AllowedHostPolicy::from_gateway_state(&state);
    if let Err(reason) = validate_host_header(request.headers(), &policy) {
        tracing::warn!(
            code = reason.code(),
            path = request.uri().path(),
            "host_guard rejected request: {reason}"
        );
        return rejection_response(reason);
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use axum::routing::get;
    use axum::Router;

    fn headers_with_host(val: &str) -> HeaderMap {
        let mut map = HeaderMap::new();
        map.insert(header::HOST, HeaderValue::from_str(val).unwrap());
        map
    }

    #[test]
    fn allows_loopback_localhost_and_trailing_dot() {
        let policy = AllowedHostPolicy::new().with_domain_suffix("ts.net");
        for valid in [
            "localhost",
            "LOCALHOST",
            "localhost:4100",
            "LOCALHOST.:4100",
            "127.0.0.1",
            "127.0.0.1:4100",
            "127.0.0.2:8080",
            "[::1]",
            "[::1]:4100",
            "macbook.tailnet.ts.net",
            "MACBOOK.TAILNET.TS.NET.:4100",
            "host.ts.net:43821",
        ] {
            let res = validate_host_header(&headers_with_host(valid), &policy);
            assert!(res.is_ok(), "expected '{valid}' to pass, got {res:?}");
        }
    }

    #[test]
    fn allows_configured_ips_and_exact_hosts() {
        let policy = AllowedHostPolicy::new()
            .with_literal_ip("100.64.0.42".parse().unwrap())
            .with_exact_host("relay.ferryx.dev")
            .with_exact_host("proxy.internal.example.");

        assert!(validate_host_header(&headers_with_host("100.64.0.42:43821"), &policy).is_ok());
        assert!(validate_host_header(&headers_with_host("relay.ferryx.dev"), &policy).is_ok());
        assert!(
            validate_host_header(&headers_with_host("RELAY.FERRYX.DEV:443"), &policy).is_ok()
        );
        assert!(
            validate_host_header(&headers_with_host("proxy.internal.example:8443"), &policy).is_ok()
        );
    }

    #[test]
    fn rejects_spoofed_and_suffix_confusion_hosts() {
        let policy = AllowedHostPolicy::new().with_domain_suffix("ts.net");
        for bad in [
            "attacker.com",
            "attacker.com:4100",
            "evil-ts.net",
            "evil-ts.net:4100",
            "ts.net",
            ".ts.net",
            "100.64.0.99:4100",
            "192.168.1.10:4100",
            "localhost.attacker.com",
        ] {
            let res = validate_host_header(&headers_with_host(bad), &policy);
            assert!(
                matches!(res, Err(HostRejection::DisallowedHost(_))),
                "expected '{bad}' to be DisallowedHost, got {res:?}"
            );
        }
    }

    #[test]
    fn rejects_malformed_duplicate_whitespace_and_userinfo() {
        let policy = AllowedHostPolicy::new();

        // Missing
        assert_eq!(
            validate_host_header(&HeaderMap::new(), &policy),
            Err(HostRejection::Missing)
        );

        // Empty
        assert_eq!(
            validate_host_header(&headers_with_host(""), &policy),
            Err(HostRejection::Empty)
        );

        // Duplicate
        let mut dup = HeaderMap::new();
        dup.append(header::HOST, HeaderValue::from_static("127.0.0.1:4100"));
        dup.append(header::HOST, HeaderValue::from_static("attacker.com"));
        assert_eq!(
            validate_host_header(&dup, &policy),
            Err(HostRejection::Duplicate)
        );

        // Whitespace
        assert_eq!(
            validate_host_header(&headers_with_host(" localhost:4100"), &policy),
            Err(HostRejection::ContainsWhitespace)
        );
        assert_eq!(
            validate_host_header(&headers_with_host("localhost:4100 "), &policy),
            Err(HostRejection::ContainsWhitespace)
        );

        // Userinfo
        assert_eq!(
            validate_host_header(&headers_with_host("user@127.0.0.1"), &policy),
            Err(HostRejection::ContainsUserinfo)
        );
        assert_eq!(
            validate_host_header(&headers_with_host("127.0.0.1@attacker.com"), &policy),
            Err(HostRejection::ContainsUserinfo)
        );

        // Invalid IPv6 / ports / double trailing dot / path smuggling
        assert_eq!(
            validate_host_header(&headers_with_host("[::1:4100"), &policy),
            Err(HostRejection::InvalidBracketedIpv6)
        );
        assert_eq!(
            validate_host_header(&headers_with_host("[not-ipv6]:4100"), &policy),
            Err(HostRejection::InvalidBracketedIpv6)
        );
        assert_eq!(
            validate_host_header(&headers_with_host("localhost:0"), &policy),
            Err(HostRejection::InvalidPort)
        );
        assert_eq!(
            validate_host_header(&headers_with_host("localhost:99999"), &policy),
            Err(HostRejection::InvalidPort)
        );
        assert_eq!(
            validate_host_header(&headers_with_host("localhost:abc"), &policy),
            Err(HostRejection::InvalidPort)
        );
        assert_eq!(
            validate_host_header(&headers_with_host("localhost:"), &policy),
            Err(HostRejection::InvalidPort)
        );
        assert_eq!(
            validate_host_header(&headers_with_host("[::1]:"), &policy),
            Err(HostRejection::InvalidPort)
        );
        assert_eq!(
            validate_host_header(&headers_with_host("localhost.."), &policy),
            Err(HostRejection::InvalidSyntax)
        );
        assert_eq!(
            validate_host_header(&headers_with_host("127.0.0.1/evil"), &policy),
            Err(HostRejection::InvalidSyntax)
        );
        assert_eq!(
            validate_host_header(&headers_with_host("::1"), &policy),
            Err(HostRejection::InvalidSyntax)
        );
    }

    #[tokio::test]
    async fn middleware_protects_merged_routes_before_cors() {
        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(crate::terminal::TerminalService::default()),
            crate::worktree::WorkspaceRegistry::new(),
        ));

        let merged_subrouter = Router::new()
            .route("/web-login/status", get(|| async { StatusCode::OK }))
            .route("/remote-desktop/status", get(|| async { StatusCode::OK }));

        let app = Router::new()
            .route("/api/v1/health", get(|| async { StatusCode::OK }))
            .merge(merged_subrouter)
            .layer(axum::middleware::from_fn_with_state(
                Arc::clone(&state),
                host_guard_layer,
            ));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        for path in [
            "/api/v1/health",
            "/web-login/status",
            "/remote-desktop/status",
        ] {
            let bad = http
                .get(format!("http://{addr}{path}"))
                .header(header::HOST, "attacker.com")
                .header(header::ORIGIN, "http://attacker.com")
                .send()
                .await
                .unwrap();
            assert_eq!(
                bad.status(),
                reqwest::StatusCode::FORBIDDEN,
                "spoofed Host must be 403 on {path}"
            );

            let good = http
                .get(format!("http://{addr}{path}"))
                .header(header::HOST, "127.0.0.1:4100")
                .send()
                .await
                .unwrap();
            assert_eq!(
                good.status(),
                reqwest::StatusCode::OK,
                "valid Host must pass on {path}"
            );
        }

        server.abort();
    }

    #[tokio::test]
    async fn create_remote_router_rejects_spoofed_host_before_cors() {
        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(crate::terminal::TerminalService::default()),
            crate::worktree::WorkspaceRegistry::new(),
        ));
        let router = crate::remote::server::create_remote_router(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        // Even with matching Origin, spoofed Host MUST be rejected with 403 and no CORS header
        for path in [
            "/api/v1/health",
            "/api/v1/capabilities",
            "/api/v1/web-login/session",
            "/api/v1/remote-desktop/status",
        ] {
            let resp = http
                .get(format!("http://{addr}{path}"))
                .header(header::HOST, "attacker.com")
                .header(header::ORIGIN, "http://attacker.com")
                .send()
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                reqwest::StatusCode::FORBIDDEN,
                "create_remote_router must return 403 for spoofed Host on {path}"
            );
            assert!(
                resp.headers().get("access-control-allow-origin").is_none(),
                "host_guard must run before CorsLayer on {path}"
            );
        }

        // Valid loopback and MagicDNS Host headers pass host_guard on /api/v1/health
        for valid_host in [
            "127.0.0.1:4100",
            "LOCALHOST.:4100",
            "[::1]:4100",
            "macbook.tailnet.ts.net:4100",
        ] {
            let resp = http
                .get(format!("http://{addr}/api/v1/health"))
                .header(header::HOST, valid_host)
                .send()
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                reqwest::StatusCode::OK,
                "valid Host '{valid_host}' must pass /api/v1/health"
            );
        }

        server.abort();
    }
}
