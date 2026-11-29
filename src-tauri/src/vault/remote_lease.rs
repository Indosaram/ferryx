//! Relay-carried sealed leases and revocation (plan todo 20).
//!
//! A remote machine never receives `vault.db` or the vault owner's keystore key. Instead, the
//! vault-owning master evaluates policy and obtains broker-side OS presence, then seals one
//! time-bounded lease plus its secret value to the remote machine's X25519 attach public key
//! using the domain-separated `ferryx-vault-lease-v1` envelope over `sealed_offer`.
//!
//! `Purpose::Http` is always refused for remote delivery (`HTTP_EXECUTED_ON_MASTER_ONLY`):
//! HTTP header injection runs exclusively on the vault-owning master.
//!
//! On the remote machine, [`RemoteVaultBroker`] holds unsealed grants solely in
//! [`zeroize::Zeroizing`] memory (never disk or logs), honours [`VaultRevokeV1`] immediately,
//! and executes only pinned programs with canonical re-hashing, cleared environment, and
//! output redaction.

use keyferryx_core::lease::Purpose;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

mod broker;
#[cfg(test)]
mod e2e_tests;
mod master;
mod redact;
mod revocation;
mod seal;
#[cfg(test)]
mod tests;

pub use broker::{PinnedExecInvocation, PinnedExecOutcome, RemoteVaultBroker, ZeroizingRemoteGrant};
pub use master::handle_remote_lease_request;
pub use revocation::{revoke_from_owner_op, RemoteLeaseRevocationHub};
pub use seal::{open_lease_payload, seal_lease_payload, SealedLeasePayload, LEASE_SEAL_PREFIX};

/// Capability advertised only while this peer supports sealed remote vault leases.
pub const VAULT_REMOTE_LEASE_CAPABILITY: &str = "vaultRemoteLeaseV1";
/// Stable error code returned before any payload is sent to a peer lacking the capability.
pub const VAULT_REMOTE_UNSUPPORTED_CODE: &str = "VAULT_REMOTE_UNSUPPORTED";
/// Stable error code returned when a remote machine requests an HTTP lease.
pub const HTTP_EXECUTED_ON_MASTER_ONLY_CODE: &str = "HTTP_EXECUTED_ON_MASTER_ONLY";

/// Request sent by a remote machine over the E2E attach/paired channel to the vault master.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultLeaseRequestV1 {
    /// Vault item UUID string.
    pub item: String,
    /// Requested lease purpose (`Purpose::Http` is always refused by the master).
    pub purpose: Purpose,
    /// Human-readable reason shown in master audit/presence context.
    pub reason: String,
    /// Identifier of the remote machine receiving the sealed grant.
    pub remote_machine_id: String,
    /// Base64-encoded 32-byte X25519 attach public key of the remote machine.
    pub remote_attach_pubkey_b64: String,
}

/// Sealed grant returned by the vault master. Never carries plaintext secrets or tokens.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultLeaseGrantV1 {
    pub lease_id: Uuid,
    pub sealed_payload_b64: String,
    pub expires_at: i64,
}

/// Revocation message broadcast by the vault master to connected remote brokers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultRevokeV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<Uuid>,
    pub revoke_all: bool,
}

/// Typed errors for remote sealed leases. Messages never contain secret values or tokens.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RemoteLeaseError {
    #[error("peer does not support remote vault leases")]
    Unsupported,
    #[error("HTTP vault leases execute on the master only")]
    HttpExecutedOnMasterOnly,
    #[error("requested purpose is not supported for remote leases")]
    UnsupportedPurpose,
    #[error("interpreter execution was not approved")]
    InterpreterNotApproved,
    #[error("remote vault lease denied by policy")]
    Denied,
    #[error("remote vault lease rejected by owner presence")]
    Rejected,
    #[error("remote vault lease is revoked")]
    Revoked,
    #[error("remote vault lease has expired")]
    Expired,
    #[error("remote vault lease maximum uses exceeded")]
    MaxUsesExceeded,
    #[error("pinned executable digest changed since lease issuance")]
    ProgramChanged,
    #[error("invalid remote vault lease request: {0}")]
    InvalidRequest(String),
    #[error("failed to seal remote vault lease payload")]
    SealFailed,
    #[error("failed to unseal remote vault lease payload")]
    UnsealFailed,
    #[error("vault broker is unavailable")]
    BrokerUnavailable,
    #[error("pinned execution failed: {0}")]
    ExecFailed(String),
}

impl RemoteLeaseError {
    /// Stable wire error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unsupported => VAULT_REMOTE_UNSUPPORTED_CODE,
            Self::HttpExecutedOnMasterOnly => HTTP_EXECUTED_ON_MASTER_ONLY_CODE,
            Self::UnsupportedPurpose => "VAULT_REMOTE_UNSUPPORTED_PURPOSE",
            Self::InterpreterNotApproved => "INTERPRETER_NOT_APPROVED",
            Self::Denied => "DENIED",
            Self::Rejected => "REJECTED",
            Self::Revoked => "REVOKED",
            Self::Expired => "EXPIRED",
            Self::MaxUsesExceeded => "MAX_USES_EXCEEDED",
            Self::ProgramChanged => "PROGRAM_CHANGED",
            Self::InvalidRequest(_) => "INVALID_REQUEST",
            Self::SealFailed => "SEAL_FAILED",
            Self::UnsealFailed => "UNSEAL_FAILED",
            Self::BrokerUnavailable => "BROKER_UNAVAILABLE",
            Self::ExecFailed(_) => "EXEC_FAILED",
        }
    }
}

/// Verifies a peer advertises [`VAULT_REMOTE_LEASE_CAPABILITY`] before any payload is sent.
///
/// # Errors
/// Returns [`RemoteLeaseError::Unsupported`] (`"VAULT_REMOTE_UNSUPPORTED"`) when absent.
pub fn require_remote_lease_capability(peer_capabilities: &[String]) -> Result<(), RemoteLeaseError> {
    if peer_capabilities
        .iter()
        .any(|cap| cap == VAULT_REMOTE_LEASE_CAPABILITY)
    {
        Ok(())
    } else {
        Err(RemoteLeaseError::Unsupported)
    }
}

/// Current Unix timestamp in whole seconds.
pub(crate) fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
}
