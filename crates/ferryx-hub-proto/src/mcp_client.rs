//! External MCP server wire DTOs (`McpAuthScheme`, `UpsertMcpServerInput`).

use serde::{Deserialize, Serialize};

use crate::ProtoError;

/// Authentication scheme used when talking to an external MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpAuthScheme {
    NoAuth,
    ApiKey,
    DcrOauth,
}

impl McpAuthScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoAuth => "no_auth",
            Self::ApiKey => "api_key",
            Self::DcrOauth => "dcr_oauth",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ProtoError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "no_auth" => Ok(Self::NoAuth),
            "api_key" => Ok(Self::ApiKey),
            "dcr_oauth" => Ok(Self::DcrOauth),
            other => Err(ProtoError::message(format!(
                "unsupported MCP auth scheme: {other}"
            ))),
        }
    }
}

fn default_enabled() -> bool {
    true
}

/// Input payload to register or update an external MCP server.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertMcpServerInput {
    pub id: Option<String>,
    pub name: String,
    pub url: String,
    pub auth_scheme: McpAuthScheme,
    pub byok_env_var: Option<String>,
    pub discovery_url: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}
