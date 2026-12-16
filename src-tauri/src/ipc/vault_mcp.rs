//! Tauri IPC commands for agent MCP server registration (`crate::vault::mcp_register`).

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::ipc::error::{IpcError, IpcErrorCode};
#[cfg(feature = "desktop")]
use crate::vault::mcp_register::AgentRegistrationStatus;
use crate::vault::mcp_register::{
    self, CliRunner, InstallMethod, McpAgent, McpRegisterError, RegistrationState,
};

/// Result returned by `cmd_vault_mcp_set`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultMcpSetResult {
    pub agent: McpAgent,
    pub enabled: bool,
    pub supported: bool,
    pub state: RegistrationState,
    pub config_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<InstallMethod>,
    pub preserved_user_entry: bool,
}

/// Converts a [`McpRegisterError`] into a structured [`IpcError`] (`{ code, message, details }`).
#[must_use]
pub fn mcp_error_to_ipc(error: McpRegisterError) -> IpcError {
    let code = IpcErrorCode::Custom(error.code().to_owned());
    let details = error.details();
    IpcError::new(code, error.to_string()).with_details(details)
}

/// Parameters for [`set_agent_registration`].
#[derive(Debug, Clone, Copy)]
pub struct SetMcpRequest<'a> {
    pub agent: &'a str,
    pub enabled: bool,
    pub home_override: Option<&'a Path>,
}

/// Core blocking handler for `cmd_vault_mcp_set`, injectable for isolated `TempDir` tests.
///
/// Disabling an agent also opts it out of automatic registration; enabling it opts it back in.
pub fn set_agent_registration(
    request: &SetMcpRequest<'_>,
    cli_runner: &dyn CliRunner,
) -> Result<VaultMcpSetResult, IpcError> {
    let parsed = McpAgent::parse(request.agent).map_err(mcp_error_to_ipc)?;
    let opt_out_path = mcp_register::opt_out_path(request.home_override);
    if request.enabled {
        let outcome = mcp_register::install(parsed, request.home_override, cli_runner)
            .map_err(mcp_error_to_ipc)?;
        mcp_register::set_opted_out(&opt_out_path, parsed, false).map_err(mcp_error_to_ipc)?;
        Ok(VaultMcpSetResult {
            agent: parsed,
            enabled: true,
            supported: true,
            state: RegistrationState::Enabled,
            config_path: outcome.config_path.to_string_lossy().into_owned(),
            backup_path: outcome
                .backup_path
                .map(|path| path.to_string_lossy().into_owned()),
            method: Some(outcome.method),
            preserved_user_entry: false,
        })
    } else {
        let outcome =
            mcp_register::uninstall(parsed, request.home_override).map_err(mcp_error_to_ipc)?;
        mcp_register::set_opted_out(&opt_out_path, parsed, true).map_err(mcp_error_to_ipc)?;
        let state = if outcome.preserved_user_entry {
            RegistrationState::UserModified
        } else {
            RegistrationState::Disabled
        };
        Ok(VaultMcpSetResult {
            agent: parsed,
            enabled: false,
            supported: true,
            state,
            config_path: outcome.config_path.to_string_lossy().into_owned(),
            backup_path: outcome
                .backup_path
                .map(|path| path.to_string_lossy().into_owned()),
            method: None,
            preserved_user_entry: outcome.preserved_user_entry,
        })
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::mcp_register::NoCliRunner;
    use tempfile::TempDir;

    #[test]
    fn unsupported_agent_serializes_structured_ipc_error() {
        let req = SetMcpRequest {
            agent: "cursor",
            enabled: true,
            home_override: None,
        };
        let err = set_agent_registration(&req, &NoCliRunner).unwrap_err();
        let json = serde_json::to_value(&err).expect("serialize IpcError");
        assert_eq!(json["code"], "AGENT_UNSUPPORTED");
        assert!(json["message"].as_str().unwrap().contains("cursor"));
        assert_eq!(json["details"]["agent"], "cursor");
    }

    #[test]
    fn unparsable_config_returns_structured_config_unparsable_ipc_error() {
        let home = TempDir::new().expect("tempdir");
        std::fs::write(home.path().join(".claude.json"), "{broken json").expect("write broken");
        let req = SetMcpRequest {
            agent: "claude",
            enabled: true,
            home_override: Some(home.path()),
        };
        let err = set_agent_registration(&req, &NoCliRunner).unwrap_err();
        let json = serde_json::to_value(&err).expect("serialize IpcError");
        assert_eq!(json["code"], "CONFIG_UNPARSABLE");
        assert!(json["details"]["path"]
            .as_str()
            .unwrap()
            .ends_with(".claude.json"));
    }

    #[test]
    fn list_and_set_dtos_carry_enabled_and_supported_flags() {
        let home = TempDir::new().expect("tempdir");
        std::fs::write(home.path().join(".claude.json"), "{}").expect("write config");
        let statuses = mcp_register::list_registrations(Some(home.path())).expect("list");
        let json = serde_json::to_value(&statuses).expect("serialize statuses");
        let rows = json.as_array().expect("status array");
        assert_eq!(
            rows.len(),
            McpAgent::ALL.len() + mcp_register::UNSUPPORTED_AGENTS.len(),
            "every known agent gets a row"
        );
        for row in rows {
            assert_eq!(row["enabled"], false, "{row}");
            let agent = row["agent"].as_str().expect("agent name");
            let supported = McpAgent::parse(agent).is_ok();
            assert_eq!(row["supported"], supported, "{row}");
        }

        let enable = SetMcpRequest {
            agent: "claude",
            enabled: true,
            home_override: Some(home.path()),
        };
        let enabled = set_agent_registration(&enable, &NoCliRunner).expect("enable");
        let json = serde_json::to_value(&enabled).expect("serialize set result");
        assert_eq!(json["agent"], "claude");
        assert_eq!(json["enabled"], true);
        assert_eq!(json["supported"], true);
        assert_eq!(json["state"], "enabled");
        assert!(json["configPath"].is_string());
        assert!(json["backupPath"].is_string());
        assert_eq!(json["method"], "config-file");
        assert_eq!(json["preservedUserEntry"], false);

        let after_enable = mcp_register::list_registrations(Some(home.path())).expect("list after");
        let after_json = serde_json::to_value(&after_enable).expect("serialize statuses after");
        let claude = after_json
            .as_array()
            .expect("array")
            .iter()
            .find(|row| row["agent"] == "claude")
            .expect("claude row");
        assert_eq!(claude["enabled"], true, "{claude}");
        assert_eq!(claude["supported"], true, "{claude}");

        let disable = SetMcpRequest {
            agent: "claude",
            enabled: false,
            home_override: Some(home.path()),
        };
        let disabled = set_agent_registration(&disable, &NoCliRunner).expect("disable");
        let disabled_json = serde_json::to_value(&disabled).expect("serialize disable result");
        assert_eq!(disabled_json["agent"], "claude");
        assert_eq!(disabled_json["enabled"], false);
        assert_eq!(disabled_json["supported"], true);
        assert_eq!(disabled_json["state"], "disabled");
    }

    #[test]
    fn set_agent_registration_round_trips_enable_and_disable_in_temp_home() {
        let home = TempDir::new().expect("tempdir");
        let enable = SetMcpRequest {
            agent: "claude",
            enabled: true,
            home_override: Some(home.path()),
        };
        let enabled = set_agent_registration(&enable, &NoCliRunner).expect("enable");
        assert_eq!(enabled.state, RegistrationState::Enabled);
        let disable = SetMcpRequest {
            agent: "claude",
            enabled: false,
            home_override: Some(home.path()),
        };
        let disabled = set_agent_registration(&disable, &NoCliRunner).expect("disable");
        assert_eq!(disabled.state, RegistrationState::Disabled);
        assert!(disabled.backup_path.is_some());
    }

    #[test]
    fn disabling_opts_the_agent_out_of_auto_registration_and_enabling_opts_it_back_in() {
        let home = TempDir::new().expect("tempdir");
        let opt_out = mcp_register::opt_out_path(Some(home.path()));
        let set = |enabled| SetMcpRequest {
            agent: "codex",
            enabled,
            home_override: Some(home.path()),
        };
        let opted_out = |agent: &str| {
            mcp_register::list_registrations(Some(home.path()))
                .expect("list")
                .into_iter()
                .find(|row| row.agent == agent)
                .expect("row")
                .auto_opted_out
        };

        set_agent_registration(&set(false), &NoCliRunner).expect("disable");
        assert!(mcp_register::load_opted_out(&opt_out).contains(&McpAgent::Codex));
        assert!(opted_out("codex"));
        assert!(!opted_out("claude"));
        let rows = mcp_register::list_registrations(Some(home.path())).expect("list");
        let json = serde_json::to_value(&rows).expect("serialize");
        let codex = json
            .as_array()
            .expect("array")
            .iter()
            .find(|row| row["agent"] == "codex")
            .expect("codex row");
        assert_eq!(codex["autoOptedOut"], true, "{codex}");

        set_agent_registration(&set(true), &NoCliRunner).expect("enable");
        assert!(mcp_register::load_opted_out(&opt_out).is_empty());
        assert!(!opted_out("codex"));
    }
}
