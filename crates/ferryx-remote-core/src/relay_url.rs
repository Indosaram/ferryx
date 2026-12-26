pub const DEFAULT_RELAY_URL: &str = "https://relay.ferryx.dev";

pub fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let clean_host = host.trim_matches(|c| c == '[' || c == ']');
    if let Ok(ip) = clean_host.parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    false
}

/// The retired public relay hostname. Pairings and daemon configs saved before the move to
/// relay.ferryx.dev still carry it (host ids embed it), and it no longer resolves to a relay.
pub const RETIRED_RELAY_ORIGIN: &str = "https://relay.checka.cc";

/// Rewrites a URL on the retired relay origin to the same path on the current default relay,
/// leaving every other URL untouched. Stored ids keep the old origin; only connections move.
pub fn live_relay_url(url: &str) -> std::borrow::Cow<'_, str> {
    match url.strip_prefix(RETIRED_RELAY_ORIGIN) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            std::borrow::Cow::Owned(format!("{DEFAULT_RELAY_URL}{rest}"))
        }
        _ => std::borrow::Cow::Borrowed(url),
    }
}
