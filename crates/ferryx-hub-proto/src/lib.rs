//! Pure wire types, protocol constants, panel contract DTOs, and push policy shared across
//! Ferryx protocol, daemon client, and gateway crates without pulling in `ferryx-hub`'s
//! runtime dependencies (`sqlx`, `usvg`/`resvg`, `ferryx-calendar`, `cron`, `zstd`).

pub mod agent_control;
pub mod effect;
pub mod fleet;
pub mod goals;
pub mod harness;
pub mod holder;
pub mod mcp_client;
pub mod sessions;
pub mod silence;
pub mod supervisor;
pub mod supervisor_chat;
pub mod supervisor_home;
pub mod sync;

/// Lightweight parse/validation error for hub wire DTOs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtoError {
    #[error("unknown {kind}: {value}")]
    Unknown { kind: &'static str, value: String },
    #[error("{0}")]
    Message(String),
}

impl ProtoError {
    pub fn message(msg: impl Into<String>) -> Self {
        Self::Message(msg.into())
    }
}
