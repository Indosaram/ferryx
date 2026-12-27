#![recursion_limit = "512"]

#[path = "../nonremote_support/mod.rs"]
mod nonremote_support;

use nonremote_support::{
    account, agent_control, cli, daemon, hub_runtime, ipc, paired_host, remote,
    scoped_contracts, ssh, supervisor_checkpoint, supervisor_final_release, supervisor_move,
    supervisor_takeover, terminal, test_e2e_relay, test_support, vault, worktree,
};

// The scope `tests` resolves through `super::*`: the hub runtime and what its suites import.
use ferryx_hub_runtime::hub_runtime::*;
use ferryx_worktree::WorkspaceRegistry;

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

#[path = "../../../ferryx-hub-runtime/tests/support/chat_relay.rs"]
mod chat_relay;

mod chat_dispatch;
mod chat_events;
mod tests;
