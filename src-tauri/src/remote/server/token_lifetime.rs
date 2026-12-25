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

/// Binds the bot a supervisor route admits to its request (see `hub_runtime::with_admission`).
pub(super) async fn bot_admission_middleware(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    crate::hub_runtime::with_admission(async move {
        let response = next.run(request).await;
        #[cfg(feature = "hub")]
        if let Some(failure) = crate::hub_runtime::admission_override() {
            return supervisor_api::service_refusal(&failure);
        }
        response
    })
    .await
}

/// Enforces the bearer token's absolute lifetime on every route and rotates it on reconnect.
///
/// An expired token is refused here with the typed `TOKEN_EXPIRED` envelope, before any handler
/// maps the failure to a generic 401. A successful reconnect inside the last week of the token's
/// lifetime answers the replacement in [`ROTATED_TOKEN_HEADER`]; the presented token keeps working
/// until its own expiry, so a client that misses the header loses nothing and retries next time.
pub(super) async fn token_lifetime_middleware(
    State(state): State<Arc<RemoteGatewayState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let token = extract_token(request.headers());
    if token
        .as_deref()
        .is_some_and(|token| state.auth_manager.token_is_expired(token))
    {
        return machine_error(StatusCode::UNAUTHORIZED, "TOKEN_EXPIRED");
    }
    let rotates = is_reconnect_route(request.uri().path());
    let user_activity = is_user_activity(request.method(), request.uri().path())
        && token
            .as_deref()
            .is_some_and(|token| state.auth_manager.token_is_known(token));
    let mut response = next.run(request).await;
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
