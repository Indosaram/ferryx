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

pub mod revocation;

pub use crate::vault::remote_lease::revocation::RevocationPage;
use serde::Deserialize;
use serde::Serialize;
use uuid::Uuid;

/// Capability advertised only while this peer supports sealed remote vault leases.
pub const VAULT_REMOTE_LEASE_CAPABILITY: &str = "vaultRemoteLeaseV1";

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
