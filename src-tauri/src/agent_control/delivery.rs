//! Re-export of [`ferryx_remote_gateway::agent_control::delivery`] plus the `hub`-gated
//! [`supervisor_fence`] helper and durable gateway delivery test suite.

pub use ferryx_remote_gateway::agent_control::delivery::*;

#[cfg(feature = "hub")]
use crate::scoped_contracts::{ScopeError, ScopeErrorCode};
#[cfg(feature = "hub")]
use std::sync::Arc;

/// The supervisor's owner fence for one delivery, asked inside the pane's input step: refused
/// (a pre-write `CONTROL_CONFLICT`) when an owner pause, cancel or correction of the hub
/// generation that owns `revocations` revoked the request before its first byte; once the
/// first byte is allowed, every later ask (the one before Enter) passes
/// ([`ferryx_hub::supervisor::delivery::Revocations::one_shot_fence`]).
#[cfg(feature = "hub")]
pub fn supervisor_fence(
    revocations: &Arc<ferryx_hub::supervisor::delivery::Revocations>,
    request_id: &str,
) -> Arc<dyn Fn() -> Result<(), ScopeError> + Send + Sync> {
    let check = Arc::clone(revocations).one_shot_fence(request_id.to_owned());
    Arc::new(move || {
        check().map_err(|code| ScopeError {
            code: ScopeErrorCode::ControlConflict,
            message: format!("{code}: the owner paused, cancelled or corrected the goal"),
            retryable: false,
            details: serde_json::Value::Null,
        })
    })
}

#[cfg(test)]
#[path = "delivery_tests.rs"]
mod tests;
