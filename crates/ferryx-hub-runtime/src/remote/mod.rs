//! Supervisor and voice gateway HTTP APIs plus internal facades over `ferryx-remote-gateway`
//! and `ferryx-remote-core`.

pub mod server;

pub use server::{
    live_voice_api, supervisor_api, supervisor_chat_api, supervisor_chat_peer_api,
    supervisor_memory_peer_api, voice_api,
};

pub(crate) use ferryx_daemon_client::remote::machine_protocol;
pub(crate) use ferryx_reference_chat::{mirror, protocol};
pub(crate) use ferryx_remote_core::{
    account_grants, account_protocol, auth, device_key, local_hostname,
};
pub(crate) use ferryx_remote_gateway::remote::state::RemoteGatewayState;
pub(crate) use ferryx_remote_gateway::remote::{
    exec_api, machine_events, machine_operation_journal, push_actor, reference_chat, resources_api,
    state, workspace_catalog,
};
pub(crate) use ferryx_remote_push::{apns, push};
pub(crate) use ferryx_remote_relay_client as relay_client;
pub(crate) use ferryx_terminal_runtime::remote_backend as backend;
