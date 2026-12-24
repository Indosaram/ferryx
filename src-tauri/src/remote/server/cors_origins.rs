//! CORS origin policy.

use super::*;

/// The web origin (`scheme://host[:port]`) of a URL; `ws`/`wss` map to `http`/`https`.
pub(super) fn web_origin(url: &str) -> Option<String> {
    let mut parsed = url::Url::parse(url.trim()).ok()?;
    let scheme = match parsed.scheme() {
        "ws" => "http",
        "wss" => "https",
        other => other,
    }
    .to_string();
    if scheme != parsed.scheme() {
        parsed.set_scheme(&scheme).ok()?;
    }
    let origin = parsed.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

/// Whether a cross-origin browser call may read this gateway's response.
///
/// Only `/api/v1/*` (minus the health probe and the push registration routes) answers
/// cross-origin; health, push registration and static assets stay same-origin, as the
/// `/api/push/*` aliases always were. Admitted origins: the gateway's own origin, the default
/// relay and the configured relay override, and the origins of this machine's saved paired
/// hosts. Never with credentials.
pub(crate) fn cors_origin_allowed(
    state: &RemoteGatewayState,
    origin: &axum::http::HeaderValue,
    parts: &axum::http::request::Parts,
) -> bool {
    let path = parts.uri.path();
    if !path.starts_with("/api/v1/")
        || path == "/api/v1/health"
        || matches!(
            path,
            "/api/v1/push/vapid-public-key"
                | "/api/v1/push/subscribe"
                | "/api/v1/push/apns"
                | "/api/v1/push/apns/unsubscribe"
                | "/api/v1/push/unsubscribe"
                | "/api/v1/push/preferences"
                | "/api/v1/push/session-mute"
                | "/api/v1/push/panel-presence"
        )
    {
        return false;
    }
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    if let Some(host) = parts
        .headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
    {
        if origin == format!("http://{host}") || origin == format!("https://{host}") {
            return true;
        }
    }
    let relay_override = state.config.read().relay_url.clone();
    let relay_allowed = std::iter::once(crate::remote::state::DEFAULT_RELAY_URL)
        .chain(relay_override.as_deref())
        .filter_map(web_origin)
        .any(|allowed| allowed == origin);
    relay_allowed
        || state
            .cors_saved_host_origins
            .read()
            .iter()
            .filter_map(|saved| web_origin(saved))
            .any(|allowed| allowed == origin)
}
