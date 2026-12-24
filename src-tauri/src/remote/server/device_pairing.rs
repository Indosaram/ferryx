//! Request credentials, socket tickets, pairing and paired-device management.

use super::*;

#[derive(Serialize)]
pub(super) struct HealthResponse {
    pub(super) status: &'static str,
    pub(super) version: &'static str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PairExchangeRequest {
    pub(super) code: String,
    pub(super) device_name: String,
    #[serde(default)]
    pub(super) installation_id: Option<String>,
    /// The pairing client's attach public key (base64 X25519). Bound to a machine-scope device
    /// so a later sealed vault lease can be addressed to it; the PIN is what authorizes it.
    #[serde(default)]
    pub(super) attach_public_key: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PairExchangeResponse {
    pub(super) token: String,
    pub(super) device: DeviceInfo,
    pub(super) machine_id: String,
    pub(super) display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) machine_attach_public_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) enrollment_epoch: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AuthQuery {
    /// Single-use credential minted by `/api/v1/socket-ticket`, used instead of a
    /// permanent device token because a browser WebSocket cannot send headers.
    pub(super) ticket: Option<String>,
    pub(super) render: Option<String>,
    pub(super) cols: Option<u16>,
    pub(super) rows: Option<u16>,
    pub(super) daemon_epoch: Option<crate::scoped_contracts::Epoch>,
    pub(super) after_sequence: Option<crate::scoped_contracts::Epoch>,
    /// `"1"` asks to displace a *reserved* foreign holder instead of being refused.
    /// Scoped to this one upgrade attempt: it is never stored, so a plain reconnect
    /// does not inherit the authority and hits `CONTROL_CONFLICT` again.
    pub(super) takeover: Option<String>,
    /// `"1"` asks a legacy terminal socket on a local PTY for sequenced input (`inputAckV1`).
    pub(super) input_ack: Option<String>,
}

pub(super) fn validated_grid_geometry(cols: u16, rows: u16) -> Option<(u16, u16)> {
    if cols == 0 || rows == 0 || cols > REMOTE_GRID_MAX_COLS || rows > REMOTE_GRID_MAX_ROWS {
        return None;
    }
    Some((cols, rows))
}

pub(super) fn requested_grid_geometry(query: &AuthQuery) -> Option<(u16, u16)> {
    validated_grid_geometry(query.cols?, query.rows?)
}

/// Reads the device bearer from the `Authorization` header ONLY.
///
/// A permanent device token must never travel in a URL: it would persist in
/// browser history and gateway access logs long after the request. Sockets, which
/// cannot set headers from a browser, use a single-use ticket instead
/// (`POST /api/v1/socket-ticket`).
pub(in crate::remote) fn extract_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(|token| token.trim().to_string())
}

/// The device whose bearer sent a request, or the 401 these routes answer without one.
pub(super) async fn authenticate_bearer(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<DeviceInfo, (StatusCode, String)> {
    let token =
        extract_token(headers).ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    state
        .auth_manager
        .validate_token_async(&token)
        .await
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))
}

/// How long a direct-gateway socket ticket stays redeemable.
///
/// Matches the relay's `SOCKET_TICKET_TTL`. A ticket only has to survive the gap
/// between minting it over HTTP and opening the socket, so the window is short.
pub(crate) const SOCKET_TICKET_TTL_SECS: u64 = 30;

/// Upper bound on tickets held for a gateway, so a client that mints without
/// connecting cannot grow the map without limit.
pub(super) const MAX_PENDING_SOCKET_TICKETS: usize = 256;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct SocketTicketRequest {
    pub(super) target: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SocketTicketResponse {
    pub(super) ticket: String,
    pub(super) expires_at: u64,
}

pub(super) fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A ticket may only name a socket route on this gateway.
pub(crate) fn valid_socket_target(target: &str) -> bool {
    target == "/api/v1/events"
        || target.strip_prefix("/api/v1/terminal/").is_some_and(|id| {
            !id.is_empty()
                && id.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':')
                })
        })
        || target.strip_prefix("/api/v1/browser/").is_some_and(|id| {
            !id.is_empty()
                && id.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':')
                })
        })
        || target == crate::remote::dag_api::DAG_SOCKET_TARGET
        || target == crate::remote::mail_api::MAIL_EVENTS_SOCKET_TARGET
        || target == crate::remote::cloud_socket::SOCKET_FORWARD_TARGET
        || target == crate::remote::exec_api::EXEC_SOCKET_TARGET
        || target == crate::remote::tcp_forward::TCP_FORWARD_TARGET
        || target == crate::remote::tcp_forward::PREVIEW_FORWARD_TARGET
        || target == crate::remote::ssh_server::SSH_TARGET
}

/// Mints a single-use ticket for one WebSocket upgrade.
///
/// The bearer is presented in the `Authorization` header and never appears in a URL. The returned
/// ticket is what the client puts in the socket query string, so a leaked URL exposes only a
/// one-shot credential that expires in seconds.
pub(super) async fn issue_socket_ticket(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(request): Json<SocketTicketRequest>,
) -> Result<Json<SocketTicketResponse>, (StatusCode, String)> {
    let token = extract_token(&headers)
        .ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".to_string()))?;
    // Authorize with the real device store, so a revoked or unknown token cannot
    // trade itself for a working ticket.
    state
        .auth_manager
        .validate_token_async(&token)
        .await
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
    if !valid_socket_target(&request.target) {
        return Err((StatusCode::BAD_REQUEST, "Unsupported socket target".into()));
    }

    let ticket = uuid::Uuid::new_v4().to_string();
    let expires_at = unix_now_secs() + SOCKET_TICKET_TTL_SECS;
    {
        let mut tickets = state.socket_tickets.lock();
        let now = unix_now_secs();
        tickets.retain(|_, (_, _, expiry)| *expiry > now);
        if tickets.len() >= MAX_PENDING_SOCKET_TICKETS {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                "Too many pending socket tickets".into(),
            ));
        }
        tickets.insert(ticket.clone(), (token, request.target, expires_at));
    }
    Ok(Json(SocketTicketResponse { ticket, expires_at }))
}

/// Redeems a ticket for the device token it was minted from, removing it so the
/// same ticket cannot authorize a second upgrade.
pub(in crate::remote) fn consume_socket_ticket(
    state: &RemoteGatewayState,
    ticket: &str,
    target: &str,
) -> Option<String> {
    let (token, issued_target, expiry) = state.socket_tickets.lock().remove(ticket)?;
    if issued_target != target || expiry <= unix_now_secs() {
        return None;
    }
    Some(token)
}

/// Resolves the bearer authorizing a WebSocket upgrade.
///
/// A `ticket` is preferred and is single-use: presenting one consumes it, so a
/// replayed URL cannot open a second socket. The `Authorization` header remains
/// accepted so existing clients keep working.
pub(super) fn socket_token(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
    query: &AuthQuery,
    target: &str,
) -> Option<String> {
    if let Some(ticket) = query.ticket.as_deref() {
        // A supplied ticket must stand on its own; falling back to another
        // credential here would let an invalid ticket be ignored rather than refused.
        return consume_socket_ticket(state, ticket, target);
    }
    extract_token(headers)
}

/// The live device authorizing a machine socket upgrade (DAG stream, exec, TCP forward, cloud
/// socket), or the 401 such a route answers.
///
/// A `ticket` is redeemed exactly like [`socket_token`] redeems one. Without a ticket the
/// `Authorization` bearer, then the route's legacy query `token` are tried. Either way the device
/// must still be live: a revoked or unknown one fails closed.
pub(in crate::remote) async fn machine_socket_device(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
    ticket: Option<&str>,
    legacy_token: Option<&str>,
    target: &str,
) -> Result<DeviceInfo, (StatusCode, String)> {
    let token = match ticket {
        Some(ticket) => consume_socket_ticket(state, ticket, target),
        None => extract_token(headers).or_else(|| legacy_token.map(str::to_owned)),
    }
    .ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".to_string()))?;
    state
        .auth_manager
        .validate_token_async(&token)
        .await
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))
}

pub(super) async fn health_check() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        version: "0.1.0",
    })
}

/// Header the relay sets on a forwarded pair exchange with the client's address.
pub(crate) const PAIRING_PEER_HEADER: &str = "x-ferryx-pairing-peer";

/// The source whose failure budget a pair exchange spends.
///
/// Relay traffic reaches the gateway through the daemon's loopback tunnel, so only
/// a loopback peer may name the original client; a direct LAN peer is identified
/// by its own socket address and cannot spoof another source.
pub(super) fn pairing_peer(
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
) -> Option<std::net::IpAddr> {
    let peer = peer?.ip();
    if peer.to_canonical().is_loopback() {
        if let Some(reported) = headers
            .get(PAIRING_PEER_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse().ok())
        {
            return Some(reported);
        }
    }
    Some(peer)
}

/// A refused pair exchange that tells the client how many guesses its source has left.
pub(super) fn pairing_failure(
    status: StatusCode,
    code: &str,
    message: &str,
    remaining_attempts: u32,
) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "code": code,
            "message": message,
            "details": { "remainingAttempts": remaining_attempts },
        })),
    )
        .into_response()
}

pub(super) async fn pair_exchange(
    State(state): State<Arc<RemoteGatewayState>>,
    peer: Option<axum::Extension<axum::extract::ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Json(payload): Json<PairExchangeRequest>,
) -> Result<Response, Refusal> {
    let identity = load_gateway_identity(Arc::clone(&state)).await?;
    let source = pairing_peer(peer.map(|axum::Extension(info)| info.0), &headers);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code_from(
            &payload.code,
            &payload.device_name,
            payload.installation_id.as_deref(),
            payload.attach_public_key.as_deref(),
            source,
        )
        .map_err(|e| match e {
            AuthError::InvalidPairingCode => pairing_failure(
                StatusCode::BAD_REQUEST,
                "INVALID_PIN",
                "Invalid pairing code",
                state.auth_manager.pairing_attempts_remaining_from(source),
            ),
            AuthError::ExpiredPairingCode => pairing_failure(
                StatusCode::UNAUTHORIZED,
                "PIN_EXPIRED",
                "Pairing code expired",
                state.auth_manager.pairing_attempts_remaining_from(source),
            ),
            AuthError::PairingRateLimited => (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::CACHE_CONTROL, "no-store")],
                Json(serde_json::json!({
                    "code": "pairing_rate_limited",
                    "error": {
                        "code": "PAIRING_RATE_LIMITED",
                        "message": "Too many failed pairing attempts from this source",
                        "retryable": true,
                    },
                })),
            )
                .into_response(),
            AuthError::Unauthorized => (StatusCode::UNAUTHORIZED, "Unauthorized").into_response(),
            AuthError::TokenExpired => machine_error(StatusCode::UNAUTHORIZED, "TOKEN_EXPIRED"),
            AuthError::Storage(err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Auth storage error: {err}"),
            )
                .into_response(),
        })?;

    // Both `attach_router::serve_direct_attach` and `RelayClient::handle_session` authenticate
    // incoming Noise IK handshakes with the canonical attach identity and enrollment record, so
    // `pair_exchange` must advertise the exact same pair.
    let (machine_attach_public_key, enrollment_epoch) = crate::ipc::run_blocking(|| {
        let attach = crate::remote::attach_identity::load_or_generate_canonical_attach_identity()
            .ok()
            .map(|id| id.public_key);
        let epoch = if attach.is_some() {
            Some(
                crate::account::enroll_client::load_enrollment_record()
                    .map(|record| record.enrollment_epoch)
                    .unwrap_or_default(),
            )
        } else {
            None
        };
        Ok((attach, epoch))
    })
    .await
    .unwrap_or((None, None));

    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(PairExchangeResponse {
            token,
            device,
            machine_id: identity.machine_id,
            display_name: identity.display_name,
            machine_attach_public_key,
            enrollment_epoch,
        }),
    )
        .into_response())
}

/// A static relay machine token (`FERRYX_MACHINE_TOKEN`) is set in this process.
pub fn machine_token_configured() -> bool {
    std::env::var("FERRYX_MACHINE_TOKEN").is_ok_and(|token| !token.trim().is_empty())
}

pub(super) async fn list_devices(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<DeviceInfo>>, (StatusCode, String)> {
    let token =
        extract_token(&headers).ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    let _device = state
        .auth_manager
        .validate_token_async(&token)
        .await
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    Ok(Json(state.auth_manager.list_devices()))
}

pub(super) async fn revoke_device(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(device_id): AxumPath<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let token =
        extract_token(&headers).ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    let device = state
        .auth_manager
        .validate_token_async(&token)
        .await
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    if device.permission != DevicePermission::Control && device.id != device_id {
        return Err((
            StatusCode::FORBIDDEN,
            "View-only device cannot revoke another device".into(),
        ));
    }

    match state.auth_manager.revoke_device(&device_id) {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err((StatusCode::NOT_FOUND, "Device not found".into())),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

#[derive(Deserialize)]
pub(super) struct SetDevicePermissionRequest {
    pub(super) permission: DevicePermission,
}

/// POST /api/v1/devices/{id}/permission. Only a Control device may change a role, and over HTTP
/// only to View: promotion to Control is owner-only via IPC. The caller is authorized before the
/// body is read.
pub(super) async fn set_device_permission(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(device_id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Result<Json<DeviceInfo>, (StatusCode, String)> {
    let token =
        extract_token(&headers).ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    let device = state
        .auth_manager
        .validate_token_async(&token)
        .await
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
    if device.permission != DevicePermission::Control {
        return Err((
            StatusCode::FORBIDDEN,
            "View-only device cannot change device permissions".into(),
        ));
    }
    let request: SetDevicePermissionRequest = serde_json::from_slice(&body).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("Invalid permission request: {e}"),
        )
    })?;
    if request.permission == DevicePermission::Control {
        return Err((
            StatusCode::FORBIDDEN,
            "Granting control is only allowed on this computer".into(),
        ));
    }
    let auth = Arc::clone(&state.auth_manager);
    crate::ipc::run_blocking(move || Ok(auth.set_device_permission(&device_id, request.permission)))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map(Json)
        .map_err(|e| match e {
            crate::remote::auth::PermissionChangeError::NotFound => {
                (StatusCode::NOT_FOUND, "Device not found".into())
            }
            crate::remote::auth::PermissionChangeError::MachineRequiresControl => {
                (StatusCode::BAD_REQUEST, e.to_string())
            }
            crate::remote::auth::PermissionChangeError::Auth(e) => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
        })
}
