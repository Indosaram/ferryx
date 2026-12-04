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

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use keyferryx_core::lease::Purpose;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroizing;

mod agent_surface;
mod broker;
#[cfg(test)]
mod broker_tests;
#[cfg(test)]
mod e2e_tests;
#[cfg(test)]
mod http_tests;
mod master;
mod master_client;
mod pins;
mod prompt;
mod redact;
mod revocation;
mod seal;
#[cfg(test)]
mod tests;

pub use agent_surface::RemoteVaultAgentSurface;
pub use broker::RemoteVaultBroker;
pub use master::handle_remote_lease_request;
pub use master_client::{MasterLeaseClient, PairedMasterLeaseClient};
pub use pins::{
    existing_pin_file_key, load_pins, resolve_pin, sha256_hex, verify_pinned_bytes, RemoteExecPin,
    RemoteExecPinStore, RemotePinParam, MAX_REMOTE_EXEC_PINS, PIN_PRESENCE_TIMEOUT,
    REMOTE_EXEC_PINS_FILE,
};
pub use prompt::{with_lease_prompt, ContextualPresence};
#[cfg(test)]
pub use revocation::run_revocation_ndjson_stream;
pub use revocation::{
    revoke_from_owner_op, RemoteLeaseRevocationHub, RevocationFrame, RevocationPage,
    REVOCATION_RING_CAPACITY,
};
pub use seal::{open_lease_payload, seal_lease_payload, SealedLeasePayload, LEASE_SEAL_PREFIX};

/// One unsealed remote lease held solely in zeroizing memory.
pub struct ZeroizingRemoteGrant {
    pub lease_id: Uuid,
    pub item_id: Uuid,
    pub principal: String,
    pub item_title: String,
    pub purpose: Purpose,
    pub expires_at: i64,
    pub max_uses: u32,
    pub uses: u32,
    secret_value: Zeroizing<String>,
}

impl ZeroizingRemoteGrant {
    #[must_use]
    pub(crate) fn secret_value(&self) -> &str {
        &self.secret_value
    }
}

impl fmt::Debug for ZeroizingRemoteGrant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ZeroizingRemoteGrant")
            .field("lease_id", &self.lease_id)
            .field("item_id", &self.item_id)
            .field("principal", &self.principal)
            .field("item_title", &self.item_title)
            .field("expires_at", &self.expires_at)
            .field("max_uses", &self.max_uses)
            .field("uses", &self.uses)
            .field("secret_value", &redact::REDACTED)
            .finish()
    }
}

/// Inputs for one pinned program execution on the remote machine.
#[derive(Clone, Debug)]
pub struct PinnedExecInvocation {
    pub params: HashMap<String, String>,
    pub cwd: PathBuf,
    pub timeout: Option<Duration>,
}

/// Redacted result of one pinned execution.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PinnedExecOutcome {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub uses: u32,
}

/// Capability advertised only while this peer supports sealed remote vault leases.
pub const VAULT_REMOTE_LEASE_CAPABILITY: &str = "vaultRemoteLeaseV1";
/// Stable error code returned before any payload is sent to a peer lacking the capability.
pub const VAULT_REMOTE_UNSUPPORTED_CODE: &str = "VAULT_REMOTE_UNSUPPORTED";
/// Stable error code returned when a remote machine requests an HTTP lease.
pub const HTTP_EXECUTED_ON_MASTER_ONLY_CODE: &str = "HTTP_EXECUTED_ON_MASTER_ONLY";

/// Request sent by a remote machine over the E2E attach/paired channel to the vault master.
///
/// The requester names an owner-authored pin rather than describing a program, so nothing about
/// what will run is decided by the machine asking.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VaultLeaseRequestV1 {
    /// Vault item UUID string.
    pub item: String,
    /// Name of the owner's remote exec pin authorizing this lease.
    pub pin: String,
    /// Human-readable reason recorded in the master's audit trail.
    pub reason: String,
    /// Identifier of the remote machine receiving the sealed grant.
    pub remote_machine_id: String,
    /// Base64-encoded 32-byte X25519 attach public key of the remote machine.
    pub remote_attach_pubkey_b64: String,
}

/// Sealed grant returned by the vault master. Never carries plaintext secrets or tokens.
///
/// The sealed payload is not echoed to the requesting agent: the remote broker unseals it into
/// `Zeroizing` memory and hands back only the lease id, which is all `exec` needs.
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

impl VaultRevokeV1 {
    /// Fail-closed revocation clearing every cached grant on a remote broker.
    #[must_use]
    pub const fn all() -> Self {
        Self {
            lease_id: None,
            principal: None,
            item_id: None,
            revoke_all: true,
        }
    }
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
    #[error("remote vault lease requires an owner approval the remote path cannot present")]
    OwnerApprovalRequired,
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
    /// The master refused the machine's identity or attach-key binding
    /// (`MACHINE_IDENTITY_MISMATCH`, `ATTACH_KEY_MISSING`, `ATTACH_KEY_MISMATCH`): re-pair, do not retry.
    #[error("this machine is not bound to the master ({0}); pair it again")]
    BindingRefused(&'static str),
    #[error("pinned execution failed: {0}")]
    ExecFailed(String),
}

impl RemoteLeaseError {
    /// The error a master's wire code names, for a refusal relayed back to a remote. Codes this
    /// enum does not produce, and the ones only a remote raises, read as `BrokerUnavailable`.
    #[must_use]
    pub fn from_master_code(code: &str) -> Self {
        match code {
            VAULT_REMOTE_UNSUPPORTED_CODE => Self::Unsupported,
            HTTP_EXECUTED_ON_MASTER_ONLY_CODE => Self::HttpExecutedOnMasterOnly,
            "VAULT_REMOTE_UNSUPPORTED_PURPOSE" => Self::UnsupportedPurpose,
            "INTERPRETER_NOT_APPROVED" => Self::InterpreterNotApproved,
            "DENIED" => Self::Denied,
            "OWNER_APPROVAL_REQUIRED" => Self::OwnerApprovalRequired,
            "REJECTED" => Self::Rejected,
            "REVOKED" => Self::Revoked,
            "EXPIRED" => Self::Expired,
            "MAX_USES_EXCEEDED" => Self::MaxUsesExceeded,
            "PROGRAM_CHANGED" => Self::ProgramChanged,
            "SEAL_FAILED" => Self::SealFailed,
            "INVALID_REQUEST" => Self::InvalidRequest("master refused the request".to_owned()),
            "MACHINE_IDENTITY_MISMATCH" => Self::BindingRefused("MACHINE_IDENTITY_MISMATCH"),
            "ATTACH_KEY_MISSING" => Self::BindingRefused("ATTACH_KEY_MISSING"),
            "ATTACH_KEY_MISMATCH" => Self::BindingRefused("ATTACH_KEY_MISMATCH"),
            _ => Self::BrokerUnavailable,
        }
    }

    /// Stable wire error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unsupported => VAULT_REMOTE_UNSUPPORTED_CODE,
            Self::HttpExecutedOnMasterOnly => HTTP_EXECUTED_ON_MASTER_ONLY_CODE,
            Self::UnsupportedPurpose => "VAULT_REMOTE_UNSUPPORTED_PURPOSE",
            Self::InterpreterNotApproved => "INTERPRETER_NOT_APPROVED",
            Self::Denied => "DENIED",
            Self::OwnerApprovalRequired => "OWNER_APPROVAL_REQUIRED",
            Self::Rejected => "REJECTED",
            Self::Revoked => "REVOKED",
            Self::Expired => "EXPIRED",
            Self::MaxUsesExceeded => "MAX_USES_EXCEEDED",
            Self::ProgramChanged => "PROGRAM_CHANGED",
            Self::InvalidRequest(_) => "INVALID_REQUEST",
            Self::SealFailed => "SEAL_FAILED",
            Self::UnsealFailed => "UNSEAL_FAILED",
            Self::BrokerUnavailable => "BROKER_UNAVAILABLE",
            Self::BindingRefused(code) => code,
            Self::ExecFailed(_) => "EXEC_FAILED",
        }
    }
}

/// Verifies a peer advertises [`VAULT_REMOTE_LEASE_CAPABILITY`] before any payload is sent.
///
/// # Errors
/// Returns [`RemoteLeaseError::Unsupported`] (`"VAULT_REMOTE_UNSUPPORTED"`) when absent.
pub fn require_remote_lease_capability(
    peer_capabilities: &[String],
) -> Result<(), RemoteLeaseError> {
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
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}
