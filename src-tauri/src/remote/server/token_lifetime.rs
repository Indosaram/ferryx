//! User activity, bot admission and token lifetime middleware.

use super::*;

/// Response header carrying the replacement bearer token after a transparent rotation.
pub const ROTATED_TOKEN_HEADER: &str = "x-ferryx-rotated-token";

/// Whether a remote device's request is the user acting, which extends the awake lease.
///
/// Reads (GET, HEAD, OPTIONS) never count: the phone polls chat history and prompts every few
/// seconds and refreshes capabilities on its own, so counting them would keep the host awake for
/// as long as the app stays open. Writes count, except the ones a client sends by itself: the
/// reconnect socket ticket, push registration and the panel-presence heartbeat, device log
/// uploads, read acknowledgements, and the supervisor traffic machines exchange on their own (a
/// new lease holder's fence, a standby's observation reports and its reads of the holder's
/// supervisor). Open sockets are counted by their attach and their input.
pub(super) fn is_user_activity(method: &axum::http::Method, path: &str) -> bool {
    use axum::http::Method;
    let writes = matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    let automatic = path == "/api/v1/socket-ticket"
        || path.starts_with("/api/v1/push/")
        || path.starts_with("/api/push/")
        || path == crate::remote::device_logs::DEVICE_LOGS_PATH
        || path.ends_with("/acknowledge-outcome")
        || is_automatic_supervisor_route(path);
    writes && !automatic
}

/// The supervisor POSTs a machine sends without its user (`paired_host::client::Operation`): a
/// new lease holder raising its fence (`SupervisorFence`), a standby's observation reports
/// (`SupervisorObserve`, from `hub_runtime::lease`) and its reads of the holder's supervisor
/// (`SupervisorRead`, from `hub_runtime::holder_forward`) and its synced-memory exchange rounds
/// (`SupervisorPeerMemorySync`, from `hub_runtime::memory_sync`).
pub(super) fn is_automatic_supervisor_route(path: &str) -> bool {
    matches!(
        path,
        "/api/v1/supervisor/fence"
            | "/api/v1/supervisor/observe"
            | "/api/v1/supervisor/peer/read"
            | "/api/v1/supervisor/peer/memory-sync"
    )
}

/// The routes a client calls when it (re)connects; only these rotate a token near its expiry.
pub(super) fn is_reconnect_route(path: &str) -> bool {
    matches!(path, "/api/v1/capabilities" | "/api/v1/socket-ticket")
}

/// A request the gateway middleware authenticated by the loopback browser session cookie, with
/// the live device the cookie names. Only [`token_lifetime_middleware`] creates it, after the
/// strict loopback, `Origin`, CSRF and signature checks; a client cannot supply it.
#[derive(Clone)]
pub(crate) struct CookieAuthenticatedDevice(pub(crate) DeviceInfo);

tokio::task_local! {
    /// Set only by [`token_lifetime_middleware`] around the handler of a cookie-authenticated
    /// request, so [`authenticate_machine_request`] resolves it to the cookie's device.
    pub(super) static COOKIE_AUTHENTICATED_DEVICE: CookieAuthenticatedDevice;
}

/// Binds the bot a supervisor route admits to its request (see `hub_runtime::with_admission`).
pub(super) async fn bot_admission_middleware(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    crate::hub_runtime::with_admission(async move {
        let response = next.run(request).await;
        match crate::hub_runtime::admission_override() {
            Some(failure) => supervisor_api::service_refusal(&failure),
            None => response,
        }
    })
    .await
}

/// Enforces the bearer token's absolute lifetime on every route and rotates it on reconnect.
///
/// An expired token is refused here with the typed `TOKEN_EXPIRED` envelope, before any handler
/// maps the failure to a generic 401. A successful reconnect inside the last week of the token's
/// lifetime answers the replacement in [`ROTATED_TOKEN_HEADER`]; the presented token keeps working
/// until its own expiry, so a client that misses the header loses nothing and retries next time.
///
/// A request without a bearer that carries this listener's browser session cookie is held to the
/// cookie rules here: a strict loopback peer and `Host`, and for a write or a WebSocket upgrade a
/// loopback `Origin` plus the session's `X-Ferryx-Csrf` value. The cookie must name a live device
/// (a revoked one is refused), which the handler then sees as a [`CookieAuthenticatedDevice`]
/// request extension and through [`authenticate_machine_request`]. A Bearer header always wins.
pub(super) async fn token_lifetime_middleware(
    State(state): State<Arc<RemoteGatewayState>>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let token = extract_token(request.headers());
    let cookie_device = match token {
        Some(_) => None,
        None => match web_session_cookie_device(&state, &request) {
            Ok(device) => device,
            Err(rejection) => {
                let code = match rejection {
                    crate::remote::web_login::WebAuthRejection::Unauthorized => "UNAUTHORIZED",
                    crate::remote::web_login::WebAuthRejection::Forbidden => "PERMISSION_DENIED",
                };
                return machine_error(rejection.status(), code);
            }
        },
    };
    if token
        .as_deref()
        .is_some_and(|token| state.auth_manager.token_is_expired(token))
    {
        return machine_error(StatusCode::UNAUTHORIZED, "TOKEN_EXPIRED");
    }
    let rotates = is_reconnect_route(request.uri().path());
    // The loopback browser session is local desktop use and never counts.
    let user_activity = is_user_activity(request.method(), request.uri().path())
        && token
            .as_deref()
            .is_some_and(|token| state.auth_manager.token_is_known(token));
    let mut response = match cookie_device {
        Some(device) => {
            request.extensions_mut().insert(device.clone());
            COOKIE_AUTHENTICATED_DEVICE
                .scope(device, next.run(request))
                .await
        }
        None => next.run(request).await,
    };
    if user_activity
        && !matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        )
    {
        state.activity_lease.touch();
    }
    let Some(token) = token.filter(|token| {
        rotates && response.status().is_success() && state.auth_manager.token_near_expiry(token)
    }) else {
        return response;
    };
    match state.auth_manager.rotate_if_near_expiry(&token) {
        Ok(Some(fresh)) => {
            if let Ok(value) = axum::http::HeaderValue::from_str(&fresh) {
                response.headers_mut().insert(ROTATED_TOKEN_HEADER, value);
            }
        }
        Ok(None) => {}
        Err(error) => tracing::warn!("device token rotation failed: {error}"),
    }
    response
}

/// Checks the loopback browser session cookie of a bearer-less request, when it carries one, and
/// returns the live device it names.
pub(super) fn web_session_cookie_device(
    state: &RemoteGatewayState,
    request: &axum::extract::Request,
) -> Result<Option<CookieAuthenticatedDevice>, crate::remote::web_login::WebAuthRejection> {
    let Some(service) = WEB_LOGIN_SERVICE.get() else {
        return Ok(None);
    };
    let bound_port = resolved_gateway_port(state);
    let cookie_prefix = format!(
        "{}=",
        crate::remote::web_login::session_cookie_name(bound_port)
    );
    let carries_cookie = request
        .headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| {
            value
                .split(';')
                .any(|pair| pair.trim_start().starts_with(&cookie_prefix))
        });
    if !carries_cookie {
        return Ok(None);
    }
    let peer = request
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|info| info.0)
        .ok_or(crate::remote::web_login::WebAuthRejection::Unauthorized)?;
    let is_ws_upgrade = request
        .headers()
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    let auth = service.authenticate_request(
        peer,
        request.method(),
        is_ws_upgrade,
        request.headers(),
        bound_port,
    )?;
    match auth {
        crate::remote::web_login::WebRequestAuth::Cookie(claims) => state
            .auth_manager
            .live_device(&claims.device_id)
            .map(|device| Some(CookieAuthenticatedDevice(device)))
            .ok_or(crate::remote::web_login::WebAuthRejection::Unauthorized),
        crate::remote::web_login::WebRequestAuth::Bearer(_) => Ok(None),
    }
}
