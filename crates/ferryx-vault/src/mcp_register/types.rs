//! Domain types, status DTOs, and typed errors for opt-in MCP registration.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::formats::ConfigFormat;

/// MCP server key registered in agent configs.
pub const MCP_SERVER_NAME: &str = "ferryx-vault";
/// Subcommand arguments passed to `ferryx-cli`.
pub const MCP_ARGS: [&str; 2] = ["vault", "mcp"];

/// One stdio MCP server `ferryx-cli` serves: the key it is registered under and the
/// `ferryx-cli` arguments that start it. An entry is Ferryx-owned only when it has exactly this
/// shape, so each server is installed, recognized and removed independently of the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpServerSpec {
    pub name: &'static str,
    pub args: &'static [&'static str],
}

/// `ferryx-cli vault mcp`, registered as `ferryx-vault`.
pub const VAULT_SERVER: McpServerSpec = McpServerSpec {
    name: MCP_SERVER_NAME,
    args: &MCP_ARGS,
};

/// Agents Ferryx detects and runs but has no safe MCP registration path for.
///
/// They are listed explicitly rather than omitted: the settings surface must be able to say "this
/// agent has no MCP support" instead of silently leaving the row out, and never show a
/// half-configured toggle. Names match `crate::agent_detect::registry` ids.
pub const UNSUPPORTED_AGENTS: [&str; 13] = [
    "antigravity",
    "aider",
    "cline",
    "copilot",
    "crush",
    "cursor",
    "droid",
    "gjc",
    "grok",
    "kimi",
    "omo",
    "omp",
    "pi",
];

/// Agents whose MCP configuration Ferryx knows how to register safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpAgent {
    Claude,
    Codex,
    OpenCode,
    Mhc,
}

impl McpAgent {
    /// Every supported agent in canonical display order.
    pub const ALL: [Self; 4] = [Self::Claude, Self::Codex, Self::OpenCode, Self::Mhc];

    /// Stable lowercase wire identifier for this agent.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::Mhc => "mhc",
        }
    }

    /// Parses an agent identifier, rejecting unknown names with `AGENT_UNSUPPORTED`.
    pub fn parse(raw: &str) -> Result<Self, McpRegisterError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "opencode" => Ok(Self::OpenCode),
            "mhc" => Ok(Self::Mhc),
            _ => Err(McpRegisterError::AgentUnsupported {
                agent: raw.to_owned(),
            }),
        }
    }

    pub const fn format(self) -> ConfigFormat {
        match self {
            Self::Claude | Self::Mhc => ConfigFormat::McpServersJson,
            Self::Codex => ConfigFormat::CodexToml,
            Self::OpenCode => ConfigFormat::OpenCodeJson,
        }
    }

    pub fn cli_add_spec(
        self,
        server: McpServerSpec,
        cli_path: &str,
    ) -> Option<(&'static str, Vec<String>)> {
        let (program, mut args): (&'static str, Vec<String>) = match self {
            Self::Claude => (
                "claude",
                vec![
                    "mcp".into(),
                    "add".into(),
                    "--scope".into(),
                    "user".into(),
                    server.name.into(),
                ],
            ),
            Self::Codex => (
                "codex",
                vec!["mcp".into(), "add".into(), server.name.into()],
            ),
            Self::OpenCode | Self::Mhc => return None,
        };
        args.push("--".into());
        args.push(cli_path.to_owned());
        args.extend(server.args.iter().map(|arg| (*arg).to_owned()));
        Some((program, args))
    }
}

impl fmt::Display for McpAgent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for McpAgent {
    type Err = McpRegisterError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Current registration state of `ferryx-vault` for one agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RegistrationState {
    Enabled,
    Disabled,
    UserModified,
}

/// Per-agent status returned by [`super::list_registrations`].
///
/// `agent` is a name rather than [`McpAgent`] so an agent Ferryx detects but cannot register for
/// appears as an explicit `supported: false` row instead of being absent from the list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRegistrationStatus {
    pub agent: String,
    pub enabled: bool,
    pub supported: bool,
    pub state: RegistrationState,
    /// Config file this agent would be registered in; empty for an unsupported agent, which has none.
    #[serde(default, skip_serializing_if = "config_path_is_empty")]
    pub config_path: PathBuf,
    pub config_exists: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// The user turned this agent off, so registering `ferryx-vault` for all detected agents
    /// skips it. Always `false` for servers other than `ferryx-vault`.
    #[serde(default)]
    pub auto_opted_out: bool,
    /// Config file an earlier Ferryx build left a registration in, while the agent is not
    /// registered in `config_path`. Uninstalling removes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_config_path: Option<PathBuf>,
}

impl AgentRegistrationStatus {
    /// The explicit "no MCP support" row for an agent Ferryx detects but cannot register.
    #[must_use]
    pub fn unsupported(agent: &str) -> Self {
        Self {
            agent: agent.to_owned(),
            enabled: false,
            supported: false,
            state: RegistrationState::Disabled,
            config_path: PathBuf::new(),
            config_exists: false,
            error_code: None,
            error_message: None,
            auto_opted_out: false,
            legacy_config_path: None,
        }
    }
}

fn config_path_is_empty(path: &Path) -> bool {
    path.as_os_str().is_empty()
}

/// Mechanism that performed an install.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InstallMethod {
    Cli,
    ConfigFile,
    AlreadyInstalled,
}

/// Parameters for [`super::install_with_options`], pinning a specific `ferryx-cli` path.
#[derive(Debug, Clone, Copy)]
pub struct InstallOptions<'a> {
    pub agent: McpAgent,
    pub home_override: Option<&'a Path>,
    pub cli_path: &'a Path,
}

/// Outcome of [`super::install`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallResult {
    pub agent: McpAgent,
    pub method: InstallMethod,
    pub config_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<PathBuf>,
}

/// Outcome of [`super::uninstall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UninstallResult {
    pub agent: McpAgent,
    pub removed: bool,
    pub preserved_user_entry: bool,
    pub config_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<PathBuf>,
}

/// Typed errors surfaced by MCP registration.
#[derive(Debug, thiserror::Error)]
pub enum McpRegisterError {
    #[error("unsupported MCP agent: {agent}")]
    AgentUnsupported { agent: String },
    #[error("agent MCP config at {} is unparsable: {detail}", path.display())]
    ConfigUnparsable { path: PathBuf, detail: String },
    #[error(
        "agent {agent} already has a user-managed \"{server}\" entry in {}",
        path.display()
    )]
    NameTaken {
        agent: McpAgent,
        server: &'static str,
        path: PathBuf,
    },
    #[error("could not determine user home directory")]
    HomeUnavailable,
    #[error("agent CLI `{program}` failed (exit {status:?}): {stderr}")]
    CliFailed {
        program: String,
        status: Option<i32>,
        stderr: String,
    },
    #[error("filesystem error at {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl McpRegisterError {
    /// Stable uppercase error code for IPC and CLI consumers.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::AgentUnsupported { .. } => "AGENT_UNSUPPORTED",
            Self::ConfigUnparsable { .. } => "CONFIG_UNPARSABLE",
            Self::NameTaken { .. } => "NAME_TAKEN",
            Self::HomeUnavailable => "HOME_UNAVAILABLE",
            Self::CliFailed { .. } => "CLI_FAILED",
            Self::Io { .. } => "IO_ERROR",
        }
    }

    /// Structured JSON details matching the error variant.
    #[must_use]
    pub fn details(&self) -> Value {
        match self {
            Self::AgentUnsupported { agent } => json!({
                "agent": agent,
                "supported": McpAgent::ALL.iter().map(|item| item.as_str()).collect::<Vec<_>>(),
            }),
            Self::ConfigUnparsable { path, detail } => json!({
                "path": path.to_string_lossy(),
                "detail": detail,
            }),
            Self::NameTaken {
                agent,
                server,
                path,
            } => json!({
                "agent": agent.as_str(),
                "serverName": server,
                "path": path.to_string_lossy(),
            }),
            Self::HomeUnavailable => json!({}),
            Self::CliFailed {
                program,
                status,
                stderr,
            } => json!({
                "program": program,
                "exitCode": status,
                "stderr": stderr,
            }),
            Self::Io { path, source } => json!({
                "path": path.to_string_lossy(),
                "kind": format!("{:?}", source.kind()),
            }),
        }
    }
}
