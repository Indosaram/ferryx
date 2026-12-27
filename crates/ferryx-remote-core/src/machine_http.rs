use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::machine_error::{ErrorEnvelope, MachineError};

pub fn machine_error(status: StatusCode, code: &str) -> Response {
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

pub fn machine_error_with_details(
    status: StatusCode,
    code: &str,
    message: &str,
    details: serde_json::Map<String, serde_json::Value>,
) -> Response {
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

/// The gateway serves an API only; there is no page to open in a browser.
pub async fn remote_fallback() -> Response {
    machine_error(StatusCode::NOT_FOUND, "NOT_FOUND")
}
