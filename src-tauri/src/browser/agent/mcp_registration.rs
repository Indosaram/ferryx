//! Thin `src-tauri` re-export over [`ferryx_cli::browser_mcp::mcp_registration`] plus the
//! desktop Tauri command wrappers for Settings > Browser > Agent access.

pub use ferryx_cli::browser_mcp::mcp_registration::*;

#[cfg(feature = "desktop")]
use crate::ipc::error::{IpcError, IpcErrorCode};
#[cfg(feature = "desktop")]
use crate::vault::mcp_register::{self, AgentRegistrationStatus, McpAgent, McpRegisterError};

#[cfg(feature = "desktop")]
fn to_ipc(error: McpRegisterError) -> IpcError {
    IpcError::new(
        IpcErrorCode::Custom(error.code().to_owned()),
        error.to_string(),
    )
    .with_details(error.details())
}

/// Settings > Browser > Agent access: the browser MCP registration of every agent.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_mcp_list<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
) -> Result<Vec<AgentRegistrationStatus>, IpcError> {
    super::Principal::for_app_webview(webview.label()).map_err(IpcError::from)?;
    crate::ipc::run_blocking(|| status(None).map_err(to_ipc)).await
}

/// Settings > Browser > Agent access: registers or removes the browser MCP server for one agent.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_mcp_set<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    agent: String,
    enabled: bool,
) -> Result<BrowserMcpChange, IpcError> {
    super::Principal::for_app_webview(webview.label()).map_err(IpcError::from)?;
    crate::ipc::run_blocking(move || {
        let agent = McpAgent::parse(&agent).map_err(to_ipc)?;
        set_registration(
            agent,
            enabled,
            None,
            &mcp_register::SystemCliRunner::default(),
        )
        .map_err(to_ipc)
    })
    .await
}
