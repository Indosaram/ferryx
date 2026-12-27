//! Router fallbacks.

use super::*;

pub use ferryx_remote_core::machine_http::remote_fallback;

pub async fn remote_method_not_allowed() -> Response {
    machine_error(StatusCode::METHOD_NOT_ALLOWED, "METHOD_NOT_ALLOWED")
}
