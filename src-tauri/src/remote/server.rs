//! Thin `src-tauri` adapter over `ferryx_remote_gateway::remote::server` that ensures mail and
//! supervisor bridges are installed before building routers or listeners, and mounts the
//! `src-tauri`-local `machine_owner_socket`, `supervisor_*_api`, and `voice_api`.

pub use ferryx_remote_gateway::remote::server::*;

#[path = "agent_control_service.rs"]
pub mod agent_control_service;
#[cfg(feature = "hub")]
#[path = "live_voice_api.rs"]
pub(crate) mod live_voice_api;
#[path = "machine_output_writer.rs"]
pub mod machine_output_writer;
#[path = "machine_owner_socket.rs"]
pub(crate) mod machine_owner_socket;
#[cfg(feature = "hub")]
#[path = "supervisor_api.rs"]
pub(crate) mod supervisor_api;
#[cfg(feature = "hub")]
#[path = "supervisor_chat_api.rs"]
pub(crate) mod supervisor_chat_api;
#[cfg(feature = "hub")]
#[path = "supervisor_chat_peer_api.rs"]
pub(crate) mod supervisor_chat_peer_api;
#[cfg(feature = "hub")]
#[path = "supervisor_memory_peer_api.rs"]
pub(crate) mod supervisor_memory_peer_api;
#[cfg(feature = "hub")]
#[path = "voice_api.rs"]
pub(crate) mod voice_api;

use crate::remote::state::RemoteGatewayState;
use axum::Router;
use std::net::SocketAddr;
use std::sync::Arc;

pub fn create_remote_router(state: Arc<RemoteGatewayState>) -> Router {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::create_remote_router(state)
}

pub async fn start_remote_server(
    state: Arc<RemoteGatewayState>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::start_remote_server(state).await
}

pub async fn start_remote_server_with_resolver(
    state: Arc<RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::start_remote_server_with_resolver(state, resolver).await
}

pub async fn start_remote_server_with_resolver_and_insecure_opt_in(
    state: Arc<RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
    allow_insecure_direct: bool,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::start_remote_server_with_resolver_and_insecure_opt_in(
        state,
        resolver,
        allow_insecure_direct,
    )
    .await
}

pub async fn start_loopback_only_remote_server(
    state: Arc<RemoteGatewayState>,
    port: u16,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::start_loopback_only_remote_server(state, port).await
}

pub async fn start_remote_server_strict_with_resolver(
    state: Arc<RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::start_remote_server_strict_with_resolver(state, resolver)
        .await
}
