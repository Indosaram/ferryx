//! Ferryx-hosted keyferryx broker.
//!
//! The core vault engine, broker host, owner IPC, holder requests, auto-sync and CLI live in
//! `crates/ferryx-vault`. This module re-exports them and retains only the desktop Tauri fill
//! handler, the `ipc::browser_cli`-backed `GuiBrowserFillProxy` adapter, and the process-local test
//! guard `broker_starts_in_this_process`.

#[cfg(test)]
mod account_mailbox_tests;
#[cfg(feature = "desktop")]
pub mod browser_fill_handler;
pub mod browser_fill_proxy;

pub use ferryx_browser_host::vault_account_mailbox as account_mailbox;
pub use ferryx_remote_gateway::remote::remote_approval;
pub use ferryx_remote_gateway::remote::remote_approval::{
    RemoteApprovalDecisionEnvelope, RemoteApprovalOffer, RemoteApprovalService,
};
#[cfg(any(test, feature = "vault-scripted-presence"))]
pub use ferryx_vault::qa_presence;
pub use ferryx_vault::{
    account_mailbox_state, approvers, auto_sync, broker_host, broker_presence,
    broker_starts_in_this_process, browser_sync_keys, cli, cloud_run_secret, cloud_secrets,
    device_sync, holder, joiner, joiner_cli, mcp_register, owner_ipc, policy_sync,
    session_principal, session_socket, store_lock, vault_home, vault_mcp, HostJoinReply, JoinError,
    JoinOutcome, RemoteApprovalError, VaultBrokerError, VaultBrokerErrorCode, VaultBrokerHost,
    VaultBrokerSlot, VaultBrokerStatus, VaultDeviceVerifier, VaultPolicySyncHook,
    BROKER_ACQUIRE_TIMEOUT, PENDING_REVOCATIONS_FILE, REMOTE_APPROVAL_CAPABILITY,
    VAULT_AGENT_PORT_FILE, VAULT_AGENT_SOCKET_FILE, VAULT_AGENT_TOKEN_FILE,
    VAULT_BROKER_CAPABILITY, VAULT_CAUSAL_CAPABILITY, VAULT_SYNC_CAPABILITY,
};

#[cfg(feature = "desktop")]
pub use browser_fill_handler::FerryxBrowserFillHandler;
pub use browser_fill_proxy::GuiBrowserFillProxy;
