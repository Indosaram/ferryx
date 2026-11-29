//! Ferryx-hosted keyferryx broker.
//!
//! The daemon owns the broker's single-writer lock for its whole lifetime. Owner operations are
//! reachable only through the daemon's `VaultOwnerV1` request, and the broker's agent surface is
//! published in the daemon runtime directory as `vault-agent.sock` (`vault-agent.port` plus
//! `vault-agent.token` where there are no unix sockets).

pub mod broker_host;
pub mod owner_ipc;
pub mod remote_lease;

pub use broker_host::{
    vault_home, VaultBrokerError, VaultBrokerErrorCode, VaultBrokerHost, VaultBrokerSlot,
    VaultBrokerStatus, BROKER_ACQUIRE_TIMEOUT, VAULT_AGENT_PORT_FILE, VAULT_AGENT_SOCKET_FILE,
    VAULT_AGENT_TOKEN_FILE, VAULT_BROKER_CAPABILITY,
};
pub use remote_lease::VAULT_REMOTE_LEASE_CAPABILITY;

/// Whether this process should start the broker at daemon startup.
///
/// The broker's writer lock is per vault home, not per runtime directory, so a test that starts a
/// daemon without isolating `FERRYX_VAULT_HOME` would take the developer's real vault. Tests
/// therefore opt in explicitly; production always starts it.
#[must_use]
pub fn broker_starts_in_this_process() -> bool {
    if std::env::var_os("FERRYX_DISABLE_VAULT_BROKER").is_some_and(|value| value != "0") {
        return false;
    }
    #[cfg(test)]
    {
        std::env::var_os("FERRYX_VAULT_HOME").is_some()
    }
    #[cfg(not(test))]
    {
        true
    }
}
