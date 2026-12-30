//! Harness wire DTOs (`HarnessKind`, `PermissionMode`, `HarnessUpsert`).

use serde::{Deserialize, Serialize};

use crate::ProtoError;

mod profiles;
pub use profiles::{
    host_harness, pane_agent, runs_configured_model, takes_model, tool_args, unattended_preset,
    Byok, Format, HarnessKind, OneShot, Output, Unattendee,
};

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
    /// The owner's command; only a `custom` profile needs one.
    #[serde(default)]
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
