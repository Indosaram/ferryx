//! Machine API error bodies and authentication.

use super::*;

pub(in crate::remote) fn machine_error(status: StatusCode, code: &str) -> Response {
    use crate::remote::machine_protocol::{ErrorEnvelope, MachineError};
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(ErrorEnvelope {
            error: MachineError {
                code: code.into(),
                message: code.into(),
                retryable: matches!(
                    code,
                    "TIMEOUT"
                        | "HOST_UNAVAILABLE"
                        | "MACHINE_SERVICE_UNAVAILABLE"
                        | "RATE_LIMITED"
                        | "CAPACITY_EXCEEDED"
                ),
                request_id: uuid::Uuid::new_v4().to_string(),
                details: serde_json::Map::new(),
            },
        }),
    )
        .into_response()
}

pub(in crate::remote) fn machine_error_with_details(
    status: StatusCode,
    code: &str,
    message: &str,
    details: serde_json::Map<String, serde_json::Value>,
) -> Response {
    use crate::remote::machine_protocol::{ErrorEnvelope, MachineError};
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(ErrorEnvelope {
            error: MachineError {
                code: code.into(),
                message: message.into(),
                retryable: matches!(
                    code,
                    "TIMEOUT"
                        | "HOST_UNAVAILABLE"
                        | "MACHINE_SERVICE_UNAVAILABLE"
                        | "RATE_LIMITED"
                        | "CAPACITY_EXCEEDED"
                ),
                request_id: uuid::Uuid::new_v4().to_string(),
                details,
            },
        }),
    )
        .into_response()
}

pub(crate) fn machine_terminal_ready(state: &RemoteGatewayState) -> bool {
    state.machine_services.as_ref().is_some_and(|services| {
        services.workspaces.catalog().is_ok()
            && services.workspaces.journal.session_revision().is_ok()
    })
}

pub(in crate::remote) fn authenticate_machine_request(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<DeviceInfo, Box<Response>> {
    if let Ok(device) = DESKTOP_REFERENCE_TRUST.try_with(DeviceInfo::clone) {
        return Ok(device);
    }
    RequestCredential::of(headers)
        .and_then(|credential| credential.device(&state.auth_manager))
        .ok_or_else(|| Box::new(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED")))
}

/// Whether the request in scope came from a paired remote device: a device bearer, not the
/// loopback browser session and not the desktop's own chat running in-process under
/// [`DESKTOP_REFERENCE_TRUST`]. Only such a request starts a turn that keeps the host awake.
pub(super) fn request_is_remote_device(headers: &HeaderMap) -> bool {
    DESKTOP_REFERENCE_TRUST.try_with(|_| ()).is_err()
        && RequestCredential::of(headers).is_some_and(|credential| credential.is_remote_device())
}

pub(in crate::remote) async fn authenticate_machine_request_async(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<DeviceInfo, Box<Response>> {
    if let Ok(device) = DESKTOP_REFERENCE_TRUST.try_with(DeviceInfo::clone) {
        return Ok(device);
    }
    // The same credential as [`authenticate_machine_request`]: the bearer, or without one the
    // browser session cookie the middleware verified for this request.
    let credential = RequestCredential::of(headers)
        .ok_or_else(|| Box::new(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED")))?;
    credential
        .device_async(&state.auth_manager)
        .await
        .ok_or_else(|| Box::new(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED")))
}

/// The response an HTTP adapter refuses a request with, boxed so `Result<_, Refusal>` stays
/// pointer-sized. It renders exactly the response it wraps.
#[derive(Debug)]
pub(crate) struct Refusal(pub(super) Box<Response>);

impl From<Response> for Refusal {
    fn from(response: Response) -> Self {
        Self(Box::new(response))
    }
}

impl From<Refusal> for Response {
    fn from(refusal: Refusal) -> Self {
        *refusal.0
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        *self.0
    }
}
