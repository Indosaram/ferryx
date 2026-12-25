//! Fail-closed SSRF guard: IP/domain classification, URL syntax validation, and (when `reqwest`
//! is enabled) connect-time DNS-pinning resolution and bounded redirect handling with cross-origin
//! credential header stripping.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::error::{HubError, Result};

/// Credential-bearing HTTP headers stripped on every cross-origin redirect hop.
pub const CREDENTIAL_HEADERS: &[&str] = &[
    "authorization",
    "x-api-key",
    "api-key",
    "proxy-authorization",
    "cookie",
];

/// Maximum number of HTTP redirect hops followed by [`fetch_with_ssrf_redirects`].
#[cfg(any(
    feature = "hub-slack",
    feature = "hub-discord",
    feature = "hub-voice",
    feature = "hub-telegram",
    feature = "hub-mcp-client",
))]
pub const MAX_REDIRECT_HOPS: usize = 5;

#[cfg(any(
    feature = "hub-slack",
    feature = "hub-discord",
    feature = "hub-voice",
    feature = "hub-telegram",
    feature = "hub-mcp-client",
))]
const DNS_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Returns `true` if `ip` belongs to any non-public IPv4 range: loopback, RFC1918 private,
/// CGNAT (`100.64.0.0/10`), link-local (`169.254.0.0/16`), `0.0.0.0/8`, benchmarking
/// (`198.18.0.0/15`), documentation, multicast, broadcast, or reserved (`>= 240.0.0.0`).
pub fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    let is_cgnat = a == 100 && (b & 0b1100_0000) == 64; // 100.64.0.0/10
    let is_this_network = a == 0; // 0.0.0.0/8
    let is_benchmarking = a == 198 && (b & 0xfe) == 18; // 198.18.0.0/15
    let is_reserved = a >= 240; // 240.0.0.0/4 (includes broadcast)
    ip.is_loopback()
        || ip.is_private()
        || is_cgnat
        || ip.is_link_local()
        || ip.is_unspecified()
        || is_this_network
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || is_benchmarking
        || is_reserved
}

/// Returns `true` if `ip` embeds an IPv4 address (IPv4-mapped `::ffff:0:0/96`, IPv4-compatible
/// `::a.b.c.d`, or NAT64 `64:ff9b::`).
pub fn is_ipv4_embedded_ipv6(ip: Ipv6Addr) -> bool {
    if ip.to_ipv4_mapped().is_some() {
        return true;
    }
    let segs = ip.segments();
    // IPv4-compatible IPv6 (::a.b.c.d) excluding :: and ::1.
    let is_v4_compat =
        segs[0..6] == [0, 0, 0, 0, 0, 0] && !ip.is_unspecified() && !ip.is_loopback();
    // NAT64 well-known prefix 64:ff9b::/96 and local-use 64:ff9b:1::/48.
    let is_nat64 = segs[0] == 0x0064 && segs[1] == 0xff9b;
    is_v4_compat || is_nat64
}

/// Returns `true` if `ip` belongs to any non-public IPv6 range: unspecified, loopback, unique
/// local (ULA), unicast link-local, multicast, IPv4-mapped/compatible, or NAT64 (`64:ff9b::`).
pub fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
        || ip.is_multicast()
        || is_ipv4_embedded_ipv6(ip)
}

/// Returns `true` if `ip` belongs to any blocked IPv4 or IPv6 range.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

/// Returns `true` if `host` names a known cloud instance metadata hostname.
pub fn is_metadata_domain(host: &str) -> bool {
    let bare = host.trim().trim_end_matches('.').to_ascii_lowercase();
    bare == "metadata.google.internal"
        || bare.ends_with(".metadata.google.internal")
        || bare == "metadata.goog"
        || bare.ends_with(".metadata.goog")
        || bare == "metadata"
        || bare == "instance-data"
        || bare == "instance-data.ec2.internal"
        || bare.ends_with(".instance-data.ec2.internal")
}

/// Returns `true` if `host` names `localhost` or any `*.localhost` subdomain.
pub fn is_loopback_domain(host: &str) -> bool {
    let bare = host.trim().trim_end_matches('.').to_ascii_lowercase();
    bare == "localhost" || bare.ends_with(".localhost")
}

/// Returns `true` if `host` is empty, a loopback domain, or a cloud metadata domain.
pub fn is_blocked_domain(host: &str) -> bool {
    let bare = host.trim().trim_end_matches('.').to_ascii_lowercase();
    bare.is_empty() || is_loopback_domain(&bare) || is_metadata_domain(&bare)
}

/// Validates that `raw` is a syntactically valid public `http` or `https` URL whose host is
/// neither a blocked domain nor a literal blocked IP address.
pub fn validate_public_http_url_syntax(raw: &str) -> Result<url::Url> {
    let parsed = url::Url::parse(raw)
        .map_err(|error| HubError::message(format!("invalid URL `{raw}`: {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(HubError::message("only http and https URLs are permitted"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(HubError::message(
            "URLs with embedded credentials are not permitted",
        ));
    }
    if parsed.port_or_known_default().is_none() {
        return Err(HubError::message("URL requires a valid port"));
    }
    match parsed.host() {
        Some(url::Host::Domain(domain)) => {
            if is_blocked_domain(domain) {
                return Err(HubError::message(format!(
                    "SSRF guard refused blocked host `{domain}`"
                )));
            }
            Ok(parsed)
        }
        Some(url::Host::Ipv4(ip)) => {
            if is_blocked_ipv4(ip) {
                return Err(HubError::message(format!(
                    "SSRF guard refused blocked IPv4 address `{ip}`"
                )));
            }
            Ok(parsed)
        }
        Some(url::Host::Ipv6(ip)) => {
            if is_blocked_ipv6(ip) {
                return Err(HubError::message(format!(
                    "SSRF guard refused blocked IPv6 address `{ip}`"
                )));
            }
            Ok(parsed)
        }
        None => Err(HubError::message("URL must include a non-empty host")),
    }
}

/// Returns `true` when `name` matches one of [`CREDENTIAL_HEADERS`] (case-insensitive).
pub fn is_credential_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    CREDENTIAL_HEADERS.contains(&lower.as_str())
}

/// Returns `true` when `a` and `b` share the exact same scheme, normalized host, and effective port.
pub fn is_same_origin(a: &url::Url, b: &url::Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str().map(str::to_ascii_lowercase) == b.host_str().map(str::to_ascii_lowercase)
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Strips credential-bearing headers from `headers` when redirecting from `from` to a different
/// origin `to` (scheme, host, or port changed).
pub fn strip_credential_headers_from_pairs(
    from: &url::Url,
    to: &url::Url,
    headers: &mut Vec<(String, String)>,
) {
    if is_same_origin(from, to) {
        return;
    }
    headers.retain(|(name, _)| !is_credential_header(name));
}

#[cfg(any(
    feature = "hub-slack",
    feature = "hub-discord",
    feature = "hub-voice",
    feature = "hub-telegram",
    feature = "hub-mcp-client",
))]
mod http_client {
    use std::net::{IpAddr, SocketAddr};
    use std::sync::Arc;
    use std::time::Duration;

    use super::{
        is_blocked_domain, is_blocked_ip, is_credential_header, is_same_origin,
        validate_public_http_url_syntax, DNS_LOOKUP_TIMEOUT, MAX_REDIRECT_HOPS,
    };
    use crate::error::{HubError, Result};

    /// Connect-time DNS resolver for `reqwest` that rejects blocked domains and any host that
    /// resolves to ANY blocked IP, closing DNS-rebinding TOCTOU windows at TCP connect time.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct SsrfSafeResolver;

    impl reqwest::dns::Resolve for SsrfSafeResolver {
        fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
            let host = name.as_str().to_owned();
            Box::pin(async move {
                if is_blocked_domain(&host) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("SSRF guard blocked host `{host}`"),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                let trimmed = host.trim_start_matches('[').trim_end_matches(']');
                if let Ok(ip) = trimmed.parse::<IpAddr>() {
                    if is_blocked_ip(ip) {
                        return Err(Box::new(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            format!("SSRF guard blocked literal IP `{ip}`"),
                        ))
                            as Box<dyn std::error::Error + Send + Sync>);
                    }
                    let addrs: reqwest::dns::Addrs =
                        Box::new(std::iter::once(SocketAddr::new(ip, 0)));
                    return Ok(addrs);
                }

                let lookup = tokio::time::timeout(
                    DNS_LOOKUP_TIMEOUT,
                    tokio::net::lookup_host((host.as_str(), 0)),
                )
                .await
                .map_err(|_| {
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("SSRF DNS lookup timed out for `{host}`"),
                    )) as Box<dyn std::error::Error + Send + Sync>
                })?
                .map_err(|error| {
                    Box::new(std::io::Error::other(format!(
                        "SSRF DNS lookup failed for `{host}`: {error}"
                    ))) as Box<dyn std::error::Error + Send + Sync>
                })?;

                let addrs: Vec<SocketAddr> = lookup.collect();
                if addrs.is_empty() {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("SSRF DNS lookup returned no addresses for `{host}`"),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                for addr in &addrs {
                    if is_blocked_ip(addr.ip()) {
                        return Err(Box::new(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            format!(
                                "SSRF guard blocked `{host}`: resolved to blocked IP `{}`",
                                addr.ip()
                            ),
                        ))
                            as Box<dyn std::error::Error + Send + Sync>);
                    }
                }
                let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
                Ok(iter)
            })
        }
    }

    /// Strips all credential headers (and any explicit `Host` header) from `headers` whenever
    /// `from` and `to` do not share the same scheme, host, and port.
    pub fn strip_credential_headers_if_cross_origin(
        from: &url::Url,
        to: &url::Url,
        headers: &mut reqwest::header::HeaderMap,
    ) {
        if is_same_origin(from, to) {
            return;
        }
        let to_remove: Vec<reqwest::header::HeaderName> = headers
            .keys()
            .filter(|name| is_credential_header(name.as_str()) || *name == reqwest::header::HOST)
            .cloned()
            .collect();
        for key in to_remove {
            headers.remove(&key);
        }
    }

    /// Builds a `reqwest::Client` hardened against SSRF: connect-time DNS pinning via
    /// [`SsrfSafeResolver`], automatic redirects disabled (use [`fetch_with_ssrf_redirects`]),
    /// proxies disabled, and bounded connect/total timeouts.
    pub fn build_ssrf_safe_client(timeout: Duration) -> Result<reqwest::Client> {
        reqwest::Client::builder()
            .dns_resolver(Arc::new(SsrfSafeResolver))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(timeout.min(Duration::from_secs(10)))
            .timeout(timeout)
            .build()
            .map_err(|error| {
                HubError::message(format!("failed to build SSRF-safe HTTP client: {error}"))
            })
    }

    /// Bounded response returned by [`fetch_with_ssrf_redirects`].
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct SsrfResponse {
        pub status: u16,
        pub body: Vec<u8>,
        pub final_url: String,
    }

    /// Executes `initial` on `client` (which should be built with [`build_ssrf_safe_client`]),
    /// manually following up to [`MAX_REDIRECT_HOPS`] redirects while re-validating every hop
    /// against [`validate_public_http_url_syntax`], stripping credential headers on cross-origin
    /// hops, and capping the streamed response body at `max_bytes`.
    pub async fn fetch_with_ssrf_redirects(
        client: &reqwest::Client,
        initial: reqwest::Request,
        max_bytes: usize,
    ) -> Result<SsrfResponse> {
        let mut current_url = validate_public_http_url_syntax(initial.url().as_str())?;
        let mut method = initial.method().clone();
        let mut headers = initial.headers().clone();
        let mut body_bytes: Option<Vec<u8>> = initial
            .body()
            .and_then(|body| body.as_bytes())
            .map(|b| b.to_vec());
        let had_streaming_body = initial.body().is_some() && body_bytes.is_none();
        let timeout = initial.timeout().copied();
        let mut first_request = Some(initial);

        for hop in 0..=MAX_REDIRECT_HOPS {
            let req = if let Some(req0) = first_request.take() {
                req0
            } else {
                let mut builder = client
                    .request(method.clone(), current_url.clone())
                    .headers(headers.clone());
                if let Some(t) = timeout {
                    builder = builder.timeout(t);
                }
                if let Some(bytes) = body_bytes.as_ref() {
                    builder = builder.body(bytes.clone());
                }
                builder.build().map_err(|error| {
                    HubError::message(format!("failed to build redirect request: {error}"))
                })?
            };

            let mut response = client.execute(req).await.map_err(|error| {
                HubError::message(format!("HTTP request failed for `{current_url}`: {error}"))
            })?;

            let status = response.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_REDIRECT_HOPS {
                    return Err(HubError::message(format!(
                        "SSRF guard aborted request: exceeded maximum of {MAX_REDIRECT_HOPS} redirects"
                    )));
                }
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        HubError::message(format!(
                            "redirect response ({}) missing Location header",
                            status.as_u16()
                        ))
                    })?;
                let next_url = current_url.join(location).map_err(|error| {
                    HubError::message(format!("invalid redirect Location `{location}`: {error}"))
                })?;
                let validated_next = validate_public_http_url_syntax(next_url.as_str())?;

                strip_credential_headers_if_cross_origin(
                    &current_url,
                    &validated_next,
                    &mut headers,
                );

                // RFC 9110 redirect semantics: 303 switches any method to GET; 301/302 switch
                // POST to GET; 307/308 preserve method and body.
                let switch_to_get = status == reqwest::StatusCode::SEE_OTHER
                    || ((status == reqwest::StatusCode::MOVED_PERMANENTLY
                        || status == reqwest::StatusCode::FOUND)
                        && method == reqwest::Method::POST);
                if switch_to_get {
                    method = reqwest::Method::GET;
                    body_bytes = None;
                    headers.remove(reqwest::header::CONTENT_LENGTH);
                    headers.remove(reqwest::header::CONTENT_TYPE);
                } else if had_streaming_body {
                    return Err(HubError::message(format!(
                        "cannot replay streaming request body across HTTP {} redirect",
                        status.as_u16()
                    )));
                }

                current_url = validated_next;
                continue;
            }

            if response
                .content_length()
                .is_some_and(|len| len > max_bytes as u64)
            {
                return Err(HubError::message(format!(
                    "HTTP response body exceeded limit of {max_bytes} bytes"
                )));
            }

            let mut buf = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|error| {
                HubError::message(format!("failed reading HTTP response body: {error}"))
            })? {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(HubError::message(format!(
                        "HTTP response body exceeded limit of {max_bytes} bytes"
                    )));
                }
                buf.extend_from_slice(&chunk);
            }

            return Ok(SsrfResponse {
                status: status.as_u16(),
                body: buf,
                final_url: current_url.to_string(),
            });
        }

        Err(HubError::message(format!(
            "SSRF guard aborted request: exceeded maximum of {MAX_REDIRECT_HOPS} redirects"
        )))
    }
}

#[cfg(any(
    feature = "hub-slack",
    feature = "hub-discord",
    feature = "hub-voice",
    feature = "hub-telegram",
    feature = "hub-mcp-client",
))]
pub use http_client::{
    build_ssrf_safe_client, fetch_with_ssrf_redirects, strip_credential_headers_if_cross_origin,
    SsrfResponse, SsrfSafeResolver,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_metadata_rfc1918_loopback_cgnat_and_reserved_ipv4() {
        for raw in [
            "169.254.169.254",
            "169.254.0.1",
            "127.0.0.1",
            "127.255.255.254",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.0.1",
            "100.64.0.1",
            "100.127.255.254",
            "0.0.0.0",
            "0.1.2.3",
            "198.18.0.1",
            "198.19.255.254",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            let ip: Ipv4Addr = raw.parse().unwrap();
            assert!(is_blocked_ipv4(ip), "{raw} must be blocked");
            assert!(is_blocked_ip(IpAddr::V4(ip)), "{raw} must be blocked");
        }

        for public in [
            "93.184.216.34",
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
        ] {
            let ip: Ipv4Addr = public.parse().unwrap();
            assert!(!is_blocked_ipv4(ip), "{public} must be allowed");
            assert!(!is_blocked_ip(IpAddr::V4(ip)), "{public} must be allowed");
        }
    }

    #[test]
    fn blocks_loopback_ula_link_local_mapped_compat_and_nat64_ipv6() {
        for raw in [
            "::",
            "::1",
            "fc00::1",
            "fd12:3456:789a::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:8.8.8.8",
            "::127.0.0.1",
            "64:ff9b::169.254.169.254",
            "64:ff9b:1::10.0.0.1",
        ] {
            let ip: Ipv6Addr = raw.parse().unwrap();
            assert!(is_blocked_ipv6(ip), "{raw} must be blocked");
            assert!(is_blocked_ip(IpAddr::V6(ip)), "{raw} must be blocked");
        }

        let public_v6: Ipv6Addr = "2606:2800:220:1:248:1893:25c8:1946".parse().unwrap();
        assert!(!is_blocked_ipv6(public_v6));
        assert!(!is_blocked_ip(IpAddr::V6(public_v6)));
    }

    #[test]
    fn blocks_metadata_and_loopback_domains() {
        for host in [
            "metadata.google.internal",
            "sub.metadata.google.internal",
            "metadata.google.internal.",
            "METADATA.GOOG",
            "metadata",
            "instance-data",
            "instance-data.ec2.internal",
            "sub.instance-data.ec2.internal",
        ] {
            assert!(is_metadata_domain(host), "{host} must be metadata domain");
            assert!(is_blocked_domain(host), "{host} must be blocked domain");
        }

        for host in ["localhost", "LOCALHOST.", "api.localhost", "a.b.localhost."] {
            assert!(is_loopback_domain(host), "{host} must be loopback domain");
            assert!(is_blocked_domain(host), "{host} must be blocked domain");
        }

        assert!(!is_blocked_domain("example.com"));
        assert!(!is_blocked_domain("mcp.example.org"));
    }

    #[test]
    fn validate_public_http_url_syntax_enforces_scheme_and_host_rules() {
        assert!(validate_public_http_url_syntax("https://mcp.example.com/v1").is_ok());
        assert!(validate_public_http_url_syntax("http://93.184.216.34:8080/rpc").is_ok());

        for bad in [
            "file:///etc/passwd",
            "ftp://example.com/file",
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1:8080/",
            "http://10.0.0.1/internal",
            "http://localhost:3000/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://instance-data.ec2.internal/",
            "http://[::ffff:169.254.169.254]/",
            "http://[64:ff9b::127.0.0.1]/",
        ] {
            assert!(
                validate_public_http_url_syntax(bad).is_err(),
                "{bad} must be rejected"
            );
        }
    }

    #[test]
    fn cross_origin_credential_header_stripping_preserves_same_origin_and_strips_cross_origin() {
        let origin_a = url::Url::parse("https://api.example.com/v1/mcp").unwrap();
        let same_origin = url::Url::parse("https://api.example.com:443/v2/mcp").unwrap();
        let diff_host = url::Url::parse("https://cdn.other.example/mcp").unwrap();
        let diff_scheme = url::Url::parse("http://api.example.com/v1/mcp").unwrap();
        let diff_port = url::Url::parse("https://api.example.com:8443/v1/mcp").unwrap();

        assert!(is_same_origin(&origin_a, &same_origin));
        assert!(!is_same_origin(&origin_a, &diff_host));
        assert!(!is_same_origin(&origin_a, &diff_scheme));
        assert!(!is_same_origin(&origin_a, &diff_port));

        let sample = || {
            vec![
                ("Authorization".to_owned(), "Bearer secret".to_owned()),
                ("X-API-Key".to_owned(), "key-123".to_owned()),
                ("Api-Key".to_owned(), "key-456".to_owned()),
                ("Proxy-Authorization".to_owned(), "Basic xyz".to_owned()),
                ("Cookie".to_owned(), "sid=abc".to_owned()),
                ("Accept".to_owned(), "application/json".to_owned()),
            ]
        };

        let mut kept = sample();
        strip_credential_headers_from_pairs(&origin_a, &same_origin, &mut kept);
        assert_eq!(kept.len(), 6, "same-origin redirect keeps headers");

        for target in [&diff_host, &diff_scheme, &diff_port] {
            let mut stripped = sample();
            strip_credential_headers_from_pairs(&origin_a, target, &mut stripped);
            assert_eq!(
                stripped,
                vec![("Accept".to_owned(), "application/json".to_owned())],
                "cross-origin redirect to {target} must strip all credential headers"
            );
        }
    }

    #[cfg(any(
        feature = "hub-slack",
        feature = "hub-discord",
        feature = "hub-voice",
        feature = "hub-telegram",
        feature = "hub-mcp-client",
    ))]
    #[test]
    fn reqwest_header_map_cross_origin_stripping_removes_all_credentials() {
        use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

        let from = url::Url::parse("https://mcp.example.com/start").unwrap();
        let to_other = url::Url::parse("https://evil.example.net/collect").unwrap();
        let to_same = url::Url::parse("https://mcp.example.com/next").unwrap();

        let make_headers = || {
            let mut headers = HeaderMap::new();
            headers.insert(
                reqwest::header::AUTHORIZATION,
                HeaderValue::from_static("Bearer super-secret"),
            );
            headers.insert(
                HeaderName::from_static("x-api-key"),
                HeaderValue::from_static("api-secret"),
            );
            headers.insert(
                HeaderName::from_static("api-key"),
                HeaderValue::from_static("api-secret-2"),
            );
            headers.insert(
                reqwest::header::PROXY_AUTHORIZATION,
                HeaderValue::from_static("Basic c2VjcmV0"),
            );
            headers.insert(
                reqwest::header::COOKIE,
                HeaderValue::from_static("session=abc"),
            );
            headers.insert(
                reqwest::header::ACCEPT,
                HeaderValue::from_static("application/json"),
            );
            headers
        };

        let mut same = make_headers();
        strip_credential_headers_if_cross_origin(&from, &to_same, &mut same);
        assert!(same.contains_key(reqwest::header::AUTHORIZATION));
        assert!(same.contains_key("x-api-key"));
        assert!(same.contains_key(reqwest::header::COOKIE));

        let mut cross = make_headers();
        strip_credential_headers_if_cross_origin(&from, &to_other, &mut cross);
        assert!(!cross.contains_key(reqwest::header::AUTHORIZATION));
        assert!(!cross.contains_key("x-api-key"));
        assert!(!cross.contains_key("api-key"));
        assert!(!cross.contains_key(reqwest::header::PROXY_AUTHORIZATION));
        assert!(!cross.contains_key(reqwest::header::COOKIE));
        assert_eq!(
            cross.get(reqwest::header::ACCEPT).unwrap(),
            "application/json"
        );
    }

    #[cfg(any(
        feature = "hub-slack",
        feature = "hub-discord",
        feature = "hub-voice",
        feature = "hub-telegram",
        feature = "hub-mcp-client",
    ))]
    #[tokio::test]
    async fn ssrf_safe_resolver_rejects_blocked_domains_and_build_client_succeeds() {
        use reqwest::dns::Resolve;

        let resolver = SsrfSafeResolver;
        for blocked in ["localhost", "metadata.google.internal", "169.254.169.254"] {
            let name: reqwest::dns::Name = blocked.parse().unwrap();
            assert!(
                resolver.resolve(name).await.is_err(),
                "SsrfSafeResolver must reject {blocked}"
            );
        }

        let client = build_ssrf_safe_client(std::time::Duration::from_secs(15)).unwrap();
        let bad_req = client
            .get("http://169.254.169.254/latest/meta-data/")
            .build()
            .unwrap();
        assert!(fetch_with_ssrf_redirects(&client, bad_req, 1024)
            .await
            .is_err());
    }
}
