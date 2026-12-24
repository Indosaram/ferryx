//! Synchronous, single-owner local daemon store. The daemon must share one instance
//! (under its mutation gate) and offload disk operations to a blocking worker.
//! No network calls, renderer state, or implicit process-global path resolution.

pub use ferryx_paired_host::PublishedOrigin;
use crate::scoped_contracts::Epoch;
use serde::Deserialize;
use serde::Serialize;
use ferryx_paired_host::PublishedOrigin;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InventoryError {
    #[error("Invalid paired host input")]
    InvalidInput,
    #[error("Paired host inventory is unavailable; original data retained")]
    Unavailable,
    #[error("Paired host inventory changed outside its owner")]
    AuthorityChanged,
    #[error("Paired host generation is stale")]
    StaleGeneration,
    #[error("Paired host requires machine authorization")]
    Unauthorized,
    #[error("Paired host generation exhausted")]
    GenerationExhausted,
    #[error("Legacy credential migration is pending")]
    MigrationPending,
    #[error("loopback http relay requires FERRYX_ALLOW_INSECURE_RELAY")]
    InsecureRelay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GrantScope {
    Mirror,
    Machine,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AuthStatus {
    Paired,
    NeedsMachineGrant,
    Revoked,
    Unknown,
}

/// The only serializable outward host projection; it cannot contain a credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostView {
    pub host_id: String,
    pub relay_origin: String,
    pub machine_id: String,
    pub display_label: String,
    pub grant_scope: GrantScope,
    pub generation: Epoch,
    pub auth_status: AuthStatus,
    pub online: bool,
    /// The saved SSH host that reaches this machine: linked explicitly, or adopted after an SSH
    /// forward's attach handshake proved it reaches this `machine_id`.
    pub ssh_host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    /// Why this saved host cannot be used. Absent when the row is available.
    /// Omitted from the wire when none, so an older client still decodes a healthy list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    /// Origins this host published for direct attach. Empty means relay only.
    ///
    /// Defaulted and omitted when empty so a reader that never learned the field still decodes
    /// the projection. The daemon protocol version was bumped with this field because a client
    /// that predates it must not be handed a projection it will reject.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub published_origins: Vec<PublishedOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MigrationReceipt {
    pub host_id: String,
    pub generation: Epoch,
}
