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

pub static ALLOW_INSECURE_RELAY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn set_allow_insecure_relay(allow: bool) {
    ALLOW_INSECURE_RELAY.store(allow, std::sync::atomic::Ordering::Relaxed);
}

pub fn is_insecure_relay_allowed() -> bool {
    ALLOW_INSECURE_RELAY.load(std::sync::atomic::Ordering::Relaxed)
        || crate::security_settings::insecure_relay_env_enabled()
}

/// Why a home relay from the canonical relay is not used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HomeRouteRefusal {
    #[error("HOME_RELAY_UNSUPPORTED: this client does not follow a home relay")]
    Unsupported,
    #[error("HOME_RELAY_NODE_INVALID: {0:?}")]
    Node(String),
    #[error("HOME_RELAY_ORIGIN_INVALID: {0}")]
    Origin(String),
    #[error("HOME_RELAY_EPOCH_INVALID: {0}")]
    Epoch(u64),
    #[error("HOME_RELAY_EPOCH_STALE: {presented} is not above {current}")]
    StaleEpoch { current: u64, presented: u64 },
}

/// Checks a published home before anything dials it, and returns it with a normalized origin.
/// The origin is https, or http when both it and the canonical relay are loopback, and it is
/// never the canonical relay itself.
pub fn check_home_relay(
    canonical_relay: &str,
    home: &crate::home_relay::HomeRelay,
) -> Result<crate::home_relay::HomeRelay, HomeRouteRefusal> {
    use crate::relay_routes::{
        check_origin_against_control, validate_node_origin, MAX_SAFE_JS_INTEGER,
    };
    if !(1..=MAX_SAFE_JS_INTEGER).contains(&home.route_epoch) {
        return Err(HomeRouteRefusal::Epoch(home.route_epoch));
    }
    let canonical = live_relay_url(canonical_relay).into_owned();
    let home_origin = validate_node_origin(&home.home_origin)
        .and_then(|origin| {
            check_origin_against_control(&origin, &[canonical.clone(), canonical])?;
            Ok(origin)
        })
        .map_err(|error| HomeRouteRefusal::Origin(error.to_string()))?;
    Ok(crate::home_relay::HomeRelay {
        home_origin,
        route_epoch: home.route_epoch,
    })
}
