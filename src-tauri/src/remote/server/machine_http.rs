//! Machine API error bodies and authentication.

use super::*;

pub(in crate::remote) use ferryx_remote_core::machine_http::{
    machine_error, machine_error_with_details,
};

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
    extract_token(headers)
        .and_then(|token| state.auth_manager.validate_token(&token).ok())
        .ok_or_else(|| Box::new(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED")))
}

/// Whether the request in scope came from a paired remote device: a device bearer, not the
/// desktop's own chat running in-process under [`DESKTOP_REFERENCE_TRUST`]. Only such a request
/// starts a turn that keeps the host awake.
pub(super) fn request_is_remote_device(headers: &HeaderMap) -> bool {
    DESKTOP_REFERENCE_TRUST.try_with(|_| ()).is_err() && extract_token(headers).is_some()
}

pub(in crate::remote) async fn authenticate_machine_request_async(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<DeviceInfo, Box<Response>> {
    if let Ok(device) = DESKTOP_REFERENCE_TRUST.try_with(DeviceInfo::clone) {
        return Ok(device);
    }
    let token = extract_token(headers)
        .ok_or_else(|| Box::new(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED")))?;
    state
        .auth_manager
        .validate_token_async(&token)
        .await
        .map_err(|_| Box::new(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED")))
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
