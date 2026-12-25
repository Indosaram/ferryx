//! Router fallbacks.

use super::*;

/// The gateway serves an API only; there is no page to open in a browser.
pub(crate) async fn remote_fallback() -> Response {
    machine_error(StatusCode::NOT_FOUND, "NOT_FOUND")
}

pub(super) async fn remote_method_not_allowed() -> Response {
    machine_error(StatusCode::METHOD_NOT_ALLOWED, "METHOD_NOT_ALLOWED")
}
