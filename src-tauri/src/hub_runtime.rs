//! Thin re-export of [`ferryx_hub_runtime::hub_runtime`] plus the `DaemonServer` /
//! `ferryx_account` / `ferryx_relay`-coupled hub runtime test suites.

pub use ferryx_hub_runtime::hub_runtime::*;

pub mod chat_dispatch;
pub mod chat_events;
pub mod chat_tokens;

#[cfg(test)]
#[allow(unused_imports)]
use {
    crate::agent_control::{AgentControlOp, AgentControlState},
    crate::daemon::client::DaemonClient,
    crate::daemon::protocol::{DaemonRequest, DaemonResponse},
    crate::daemon::server::DaemonServer,
    crate::remote::reference_chat::types::{ReferencePart, ReferencePromptAnswer, ReferenceTurn},
    crate::remote::state::RemoteGatewayState,
    async_trait::async_trait,
    ferryx_hub::agent_control::{AgentControl, AgentOp, TaskLauncher},
    ferryx_hub::running_bot::BotSlot,
    ferryx_hub::sessions::watch::Observation,
    ferryx_hub::{Hub, HubConfig, HubError},
    ferryx_hub_runtime::HubDaemonHost,
    serde_json::{json, Value},
    std::sync::Arc,
};

#[cfg(test)]
mod tests;
