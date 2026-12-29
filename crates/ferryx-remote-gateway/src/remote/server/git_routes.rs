//! Tombstones for the removed phone git writes: an older phone is told the route is gone, after
//! the same authorization the route had before. No body is read.

use super::*;

fn route_removed() -> Response {
    (
        StatusCode::GONE,
        Json(serde_json::json!({
            "code": "ROUTE_REMOVED",
            "message": "Git actions were removed from Ferryx on the phone. Ask an agent or use a terminal."
        })),
    )
        .into_response()
}

/// The removed commit, push, Land and pull request routes: machine Control devices only.
pub async fn removed_git_write_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    match machine_control_device(&state, &headers) {
        Ok(_) => route_removed(),
        Err(response) => *response,
    }
}

/// The removed `POST /api/v1/approvals/issue`: any Control device.
pub async fn removed_approval_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    match authenticate_bearer(&state, &headers).await {
        Ok(device) if device.permission == DevicePermission::Control => route_removed(),
        Ok(_) => machine_error(StatusCode::FORBIDDEN, "PERMISSION_DENIED"),
        Err((status, _)) => machine_error(status, "UNAUTHORIZED"),
    }
}
