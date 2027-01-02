//! What a Machine device the owner has scoped may still call.
//!
//! A Machine pairing normally holds host-wide powers (exec, files, tunnels, agent control). Any
//! one of them would walk around a session scope, so once the owner scopes the device every route
//! is refused except those that check the grant themselves or reveal nothing about the host.

use super::*;

/// Whether a scoped device may call `path`. Session-carrying routes listed here run their own
/// grant check.
pub fn scoped_route_allowed(method: &axum::http::Method, path: &str) -> bool {
    const ANY: [&str; 7] = [
        "/api/v1/health",
        "/api/v1/capabilities",
        "/api/v1/pair/exchange",
        "/api/v1/socket-ticket",
        "/api/v1/events",
        "/api/v1/direct/offer",
        "/api/v1/direct/webrtc/offer",
    ];
    const PREFIXES: [&str; 5] = [
        "/api/v1/terminal/",
        "/api/v1/agent-history/",
        "/api/v1/reference-chat/",
        "/api/v1/push/",
        "/api/push/",
    ];
    // Search and read page the whole host's history index, which no session grant can bound.
    // Only the per-session `/api/v1/agent-history/{sessionId}` route checks the grant.
    const HOST_WIDE: [&str; 2] = ["/api/v1/agent-history/search", "/api/v1/agent-history/read"];
    const READS: [&str; 2] = ["/api/v1/sessions", "/api/v1/workspace/state"];
    if HOST_WIDE.contains(&path) {
        return false;
    }
    let read = method == axum::http::Method::GET || method == axum::http::Method::OPTIONS;
    ANY.contains(&path)
        || path == crate::remote::api_catalog::LLMS_TXT_PATH
        || path == crate::remote::api_catalog::API_HELP_PATH
        || PREFIXES.iter().any(|prefix| path.starts_with(prefix))
        || (read
            && (READS.contains(&path)
                || path.starts_with("/api/v1/sessions/")
                || path.starts_with("/api/v1/themes")))
}

pub async fn scoped_device_middleware(
    State(state): State<Arc<RemoteGatewayState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if !state.device_grants.has_owner_scopes()
        || scoped_route_allowed(request.method(), request.uri().path())
    {
        return next.run(request).await;
    }
    // Every credential a route may accept: the bearer header, the legacy `?token=` query and a
    // socket ticket, which may have been minted before the owner scoped the device.
    let query = request.uri().query().unwrap_or_default();
    let tokens: Vec<String> = extract_token(request.headers())
        .into_iter()
        .chain(
            url::form_urlencoded::parse(query.as_bytes()).filter_map(|(key, value)| {
                match key.as_ref() {
                    "token" => Some(value.into_owned()),
                    "ticket" => state
                        .socket_tickets
                        .lock()
                        .get(value.as_ref())
                        .map(|(token, _, _)| token.clone()),
                    _ => None,
                }
            }),
        )
        .collect();
    for token in tokens {
        if let Ok(device) = state.auth_manager.validate_token_async(&token).await {
            if device.access_scope == DeviceAccessScope::Machine && state.grant_scoped(&device) {
                return grant_refusal_response(
                    crate::remote::device_grants::GrantRefusal::WorkspaceNotGranted,
                )
                .into_response();
            }
        }
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::scoped_route_allowed;
    use axum::http::Method;

    #[test]
    fn a_scoped_device_keeps_session_routes_and_loses_host_wide_ones() {
        for path in [
            "/api/v1/terminal/s1",
            "/api/v1/reference-chat/s1/history",
            "/api/v1/agent-history/s1",
            "/api/v1/events",
        ] {
            assert!(scoped_route_allowed(&Method::GET, path), "{path}");
        }
        assert!(scoped_route_allowed(&Method::GET, "/api/v1/sessions"));
        for path in ["/api/v1/agent-history/search", "/api/v1/agent-history/read"] {
            assert!(!scoped_route_allowed(&Method::GET, path), "{path}");
        }
        assert!(!scoped_route_allowed(&Method::POST, "/api/v1/sessions"));
        for path in [
            "/api/v1/exec/jobs",
            "/api/v1/exec/stream",
            "/api/v1/tunnel/tcp",
            "/api/v1/tunnel/ssh",
            "/api/v1/workspace/file-read",
            "/api/v1/agent-control/spawn",
            "/api/v1/devices",
            "/api/v1/workspace/select",
        ] {
            assert!(!scoped_route_allowed(&Method::POST, path), "{path}");
        }
    }
}
