//! Single-writer broker with strictly separated agent and owner surfaces.

pub mod agent;
pub mod approvers;
pub mod broker;
pub mod capability;
pub mod exec;
pub mod grants;
pub mod holder;
pub mod http;
pub mod http_error;
pub mod http_policy;
pub mod http_redaction;
pub mod http_response;
pub mod identity_broker;
pub mod owner;
pub mod protocol;
pub mod provider_admin;
pub mod redact;
pub mod server;
mod signed_row;
pub mod transport;
pub mod use_layer;

pub use agent::{AgentMethod, CallerTrust};
pub use approvers::Approver;
pub use broker::{
    Broker, BrokerConfig, BrokerError, BrowserFillFuture, BrowserFillHandler, BrowserFillOutcome,
    BrowserFillRequest,
};
pub use capability::{CapabilityIntegrityEvent, CapabilityMap};
pub use identity_broker::{device_id, identity_store};
pub use protocol::{
    approval_request_digest, Envelope, ErrorBody, Principal, RemoteAttestation, Reply,
};
pub use server::{default_endpoints, start_all, stop_all};

/// Maps a broker error to the stable wire error code shared by both surfaces.
#[must_use]
pub fn error_code(error: &BrokerError) -> &str {
    match error {
        BrokerError::Busy => "BROKER_BUSY",
        BrokerError::Stopped => "BROKER_STOPPED",
        BrokerError::BadRequest(_) => "BAD_REQUEST",
        BrokerError::MethodNotAvailable => "METHOD_NOT_AVAILABLE",
        BrokerError::Unauthorized => "UNAUTHORIZED",
        BrokerError::NotImplemented => "NOT_IMPLEMENTED",
        BrokerError::Unsupported => "UNSUPPORTED",
        BrokerError::Denied => "DENIED",
        BrokerError::Rejected { .. } => "REJECTED",
        BrokerError::InterpreterRefused => "INTERPRETER_REFUSED",
        BrokerError::Presence(error) => broker::presence_error_code(error),
        BrokerError::Identity(_) => "IDENTITY_FAILED",
        BrokerError::Store(_) => "STORE_FAILED",
        BrokerError::Capability(_) => "CAPABILITY_INTEGRITY_FAILED",
        BrokerError::Lease(_) => "LEASE_FAILED",
        BrokerError::LeaseState(_) => "LEASE_STATE_FAILED",
        BrokerError::Policy(_) => "POLICY_FAILED",
        BrokerError::Audit(_) => "AUDIT_FAILED",
        BrokerError::Transport(_) => "TRANSPORT_FAILED",
        BrokerError::Json(_) => "BAD_REQUEST",
        BrokerError::Exec(error) => error.code(),
        BrokerError::Http(error) => http_error::error_code(error),
        BrokerError::Provider(error) => error.code(),
        BrokerError::Use(error) => error.code(),
        BrokerError::Holder(error) => &error.code,
    }
}

/// Key under which the signed agent capability envelope is persisted in store meta.
pub const CAPABILITY_KEY: &str = capability::CAPABILITY_KEY;

/// Key under which session capabilities are persisted in store meta.
pub const SESSION_CAPABILITY_KEY: &str = "session_capabilities";
