//! Refusals raised by brokered HTTP delivery and their stable wire codes.

use uuid::Uuid;

use crate::audit::Event;
use crate::store::ItemId;

use super::broker::{Broker, BrokerError};

/// Refusals with stable, machine-readable codes.
#[derive(Clone, Debug, thiserror::Error, Eq, PartialEq)]
#[non_exhaustive]
pub enum HttpError {
    /// The URL scheme is not allowed for this target.
    #[error("insecure URL scheme")]
    InsecureScheme,
    /// The target host is not in the lease allowlist.
    #[error("host is not allowed by the lease")]
    HostNotAllowed,
    /// The agent tried to set the broker-owned header.
    #[error("the lease header cannot be set by the agent")]
    ForbiddenHeaderOverride,
    /// A header name or value contained a control byte.
    #[error("invalid agent-supplied header")]
    InvalidHeader,
    /// The redirect chain exceeded the hop limit.
    #[error("too many redirects")]
    TooManyRedirects,
    /// The response body exceeded the configured limit.
    #[error("response body is too large")]
    ResponseTooLarge,
    /// The lease did not carry HTTP authority.
    #[error("lease purpose is not http")]
    WrongPurpose,
    /// The lease token could not be decoded after verification.
    #[error("lease token is malformed")]
    InvalidLease,
    /// A required request field was missing or invalid.
    #[error("invalid http request: {0}")]
    InvalidRequest(String),
    /// The network exchange failed without exposing response data.
    #[error("http exchange failed: {0}")]
    Exchange(String),
}

/// Stable error code emitted on the agent wire.
#[must_use]
pub fn error_code(error: &HttpError) -> &'static str {
    match error {
        HttpError::InsecureScheme => "INSECURE_SCHEME",
        HttpError::HostNotAllowed => "HOST_NOT_ALLOWED",
        HttpError::ForbiddenHeaderOverride => "FORBIDDEN_HEADER_OVERRIDE",
        HttpError::InvalidHeader => "INVALID_HEADER",
        HttpError::TooManyRedirects => "TOO_MANY_REDIRECTS",
        HttpError::ResponseTooLarge => "RESPONSE_TOO_LARGE",
        HttpError::WrongPurpose => "WRONG_PURPOSE",
        HttpError::InvalidLease => "LEASE_FAILED",
        HttpError::InvalidRequest(_) => "BAD_REQUEST",
        HttpError::Exchange(_) => "HTTP_FAILED",
    }
}

/// Audits one refusal and wraps it for the agent wire.
///
/// # Errors
/// Returns an audit failure instead of the refusal when the event cannot be appended.
pub(crate) fn deny(
    broker: &Broker,
    principal: &str,
    item_id: Option<ItemId>,
    lease_id: Option<Uuid>,
    error: HttpError,
) -> Result<BrokerError, BrokerError> {
    let denial_reason = match error {
        HttpError::HostNotAllowed => "host_mismatch",
        _ => "policy_deny",
    };
    broker.record_denied(
        Event::LeaseDenied,
        principal,
        item_id,
        lease_id,
        denial_reason,
    )?;
    Ok(BrokerError::Http(error))
}
