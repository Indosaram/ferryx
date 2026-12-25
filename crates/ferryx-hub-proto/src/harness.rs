//! Harness wire DTOs (`HarnessKind`, `PermissionMode`, `HarnessUpsert`).

use serde::{Deserialize, Serialize};

use crate::ProtoError;

/// Supported supervisor/worker harness kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessKind {
    Mhc,
    ClaudeCode,
    Codex,
    OpenCode,
    Cursor,
    Acp,
    Custom,
}

impl HarnessKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mhc => "mhc",
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::Cursor => "cursor",
            Self::Acp => "acp",
            Self::Custom => "custom",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ProtoError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mhc" => Ok(Self::Mhc),
            "claude_code" | "claude-code" | "claude" => Ok(Self::ClaudeCode),
            "codex" => Ok(Self::Codex),
            "opencode" | "open_code" => Ok(Self::OpenCode),
            "cursor" => Ok(Self::Cursor),
            "acp" => Ok(Self::Acp),
            "custom" => Ok(Self::Custom),
            other => Err(ProtoError::message(format!(
                "unsupported harness kind: {other}"
            ))),
        }
    }

    pub fn default_byok_env_var(self) -> Option<&'static str> {
        match self {
            Self::ClaudeCode => Some("ANTHROPIC_API_KEY"),
            Self::Codex => Some("OPENAI_API_KEY"),
            Self::Cursor => Some("CURSOR_API_KEY"),
            Self::Mhc | Self::OpenCode | Self::Acp | Self::Custom => None,
        }
    }
}

/// Execution permission mode recorded on every runtime stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    #[default]
    Supervised,
    Auto,
    Plan,
    FullAccess,
}

impl PermissionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Supervised => "supervised",
            Self::Auto => "auto",
            Self::Plan => "plan",
            Self::FullAccess => "full_access",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ProtoError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "supervised" => Ok(Self::Supervised),
            "auto" => Ok(Self::Auto),
            "plan" => Ok(Self::Plan),
            "full_access" | "full-access" => Ok(Self::FullAccess),
            other => Err(ProtoError::message(format!(
                "unsupported permission mode: {other}"
            ))),
        }
    }
}

fn default_true() -> bool {
    true
}

/// Input payload to create or update a harness profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessUpsert {
    pub id: Option<String>,
    pub name: String,
    pub kind: HarnessKind,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub default_model: Option<String>,
    pub byok_provider: Option<String>,
    pub byok_env_var: Option<String>,
    #[serde(default)]
    pub permission_mode: PermissionMode,
    #[serde(default = "default_true")]
    pub enabled: bool,
}
