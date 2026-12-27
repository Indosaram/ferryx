//! Tauri IPC commands for agent MCP server registration (`crate::vault::mcp_register`).

#[cfg(feature = "desktop")]
use crate::ipc::error::IpcError;
#[cfg(feature = "desktop")]
use crate::vault::mcp_register::{self, AgentRegistrationStatus};

pub use ferryx_vault::vault_mcp::{
    mcp_error_to_ipc, set_agent_registration, SetMcpRequest, VaultMcpSetResult,
};

/// Lists MCP registration state (`enabled`, `disabled`, `user-modified`) per supported agent.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_vault_mcp_list() -> Result<Vec<AgentRegistrationStatus>, IpcError> {
    crate::ipc::run_blocking(|| mcp_register::list_registrations(None).map_err(mcp_error_to_ipc))
        .await
}

/// Enables or disables `ferryx-vault` MCP registration for a single agent.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_vault_mcp_set(
    agent: String,
    enabled: bool,
) -> Result<VaultMcpSetResult, IpcError> {
    crate::ipc::run_blocking(move || {
        let request = SetMcpRequest {
            agent: &agent,
            enabled,
            home_override: None,
        };
        set_agent_registration(&request, &mcp_register::SystemCliRunner::default())
    })
    .await
}
