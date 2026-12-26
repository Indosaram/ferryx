//! Ferryx-hosted keyferryx broker.
//!
//! The core vault engine, broker host, owner IPC, remote sealed leases, auto-sync and CLI live in
//! `crates/ferryx-vault`. This module re-exports them and retains only the desktop Tauri fill
//! handler, the `ipc::browser_cli`-backed `GuiBrowserFillProxy` adapter, the process-local test
//! guard `broker_starts_in_this_process`, and the `DaemonServer`/`remote::server` integration tests.

#[cfg(all(test, unix))]
mod broker_handover_tests;
#[cfg(feature = "desktop")]
pub mod browser_fill_handler;
pub mod browser_fill_proxy;
#[cfg(test)]
mod remote_lease_http_tests;

#[cfg(any(test, feature = "vault-scripted-presence"))]
pub use ferryx_vault::qa_presence;
pub use ferryx_vault::{
    auto_sync, broker_host, broker_presence, broker_starts_in_this_process, browser_sync_keys, cli,
    cloud_run_secret, cloud_secrets, device_sync, joiner, joiner_cli, mcp_register, owner_ipc,
    remote_lease, remote_service, session_principal, session_socket, store_lock, vault_home,
    vault_mcp, HostJoinReply, JoinError, JoinOutcome, VaultBrokerError, VaultBrokerErrorCode,
    VaultBrokerHost, VaultBrokerSlot, VaultBrokerStatus, BROKER_ACQUIRE_TIMEOUT,
    PENDING_REVOCATIONS_FILE, VAULT_AGENT_PORT_FILE, VAULT_AGENT_SOCKET_FILE,
    VAULT_AGENT_TOKEN_FILE, VAULT_BROKER_CAPABILITY, VAULT_REMOTE_LEASE_CAPABILITY,
    VAULT_SYNC_CAPABILITY,
};

#[cfg(feature = "desktop")]
pub use browser_fill_handler::FerryxBrowserFillHandler;
pub use browser_fill_proxy::GuiBrowserFillProxy;
