use serde::{Deserialize, Serialize};

/// Advertised by a host that accepts `agentContinue` and builds the continuation argv itself.
pub const TERMINAL_CONTINUE_CAPABILITY: &str = "terminalContinueV1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentProviderSessionKey {
    SessionId,
    ConversationId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentLauncher {
    Mhc,
}

/// Whether `agent` keeps its sessions in omo's store. `maho` is the `mhc` binary, omo's Rust
/// rewrite, and shares omo's config, memory and sessions whether or not a launcher was recorded.
pub fn uses_omo_store(agent: &str) -> bool {
    matches!(agent, "omo" | "maho")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProviderSession {
    pub key: AgentProviderSessionKey,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher: Option<AgentLauncher>,
}
