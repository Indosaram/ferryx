//! Single-writer broker host owned by one Ferryx daemon generation.
//!
//! `Broker::start` acquires `<home>/broker.lock` and keeps it until [`VaultBrokerHost::stop`].
//! A second host in the same home reports `BROKER_BUSY` and leaves the first untouched. All
//! blocking filesystem, keystore, SQLite and identity work runs on a blocking worker, so no
//! executor thread is held across it.
//!
//! Only the agent surface is bound. Owner operations reach the broker through the daemon's
//! `VaultOwnerV1` request, so no second local client can drive the owner surface directly.

use serde::Deserialize;
use serde::Serialize;

/// Capability advertised only while this daemon holds the broker writer lock.
pub const VAULT_BROKER_CAPABILITY: &str = "vaultBrokerV1";

/// Degraded-start reasons. A broker failure never stops the Ferryx daemon.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum VaultBrokerErrorCode {
    KeychainUnavailable,
    BrokerBusy,
    BrokerUnavailable,
}

/// Observable broker state, also carried by `VaultStatusV1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultBrokerStatus {
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<VaultBrokerErrorCode>,
    pub writer_epoch: u64,
    /// When a remote lease surface stopped itself for a security reason, its stable stop code.
    /// `None` for normal local-broker status or healthy remote mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_stop_reason: Option<String>,
}

impl VaultBrokerStatus {
    /// The state of a daemon whose broker is not (or no longer) running.
    #[must_use]
    pub const fn unavailable() -> Self {
        Self {
            ready: false,
            code: Some(VaultBrokerErrorCode::BrokerUnavailable),
            writer_epoch: 0,
            remote_stop_reason: None,
        }
    }
}
