//! Adapter over `ferryx_remote_gateway::remote::server` that ensures mail and supervisor
//! gateway bridges are installed before building routers or listeners, and exposes
//! `machine_owner_socket`.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;

#[cfg(test)]
#[path = "../../../../src-tauri/tests/support/machine_input_fixture.rs"]
pub(crate) mod machine_input_fixture;
#[path = "machine_owner_socket.rs"]
pub mod machine_owner_socket;
#[cfg(feature = "hub")]
pub use ferryx_hub_runtime::remote::server::{
    live_voice_api, supervisor_api, supervisor_chat_api, supervisor_chat_peer_api,
    supervisor_memory_peer_api, voice_api,
};
pub use ferryx_remote_gateway::remote::server::*;

pub fn create_remote_router(state: Arc<crate::remote::state::RemoteGatewayState>) -> Router {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::create_remote_router(state)
}

pub async fn start_remote_server(
    state: Arc<crate::remote::state::RemoteGatewayState>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::start_remote_server(state).await
}

pub async fn start_remote_server_with_resolver(
    state: Arc<crate::remote::state::RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::start_remote_server_with_resolver(state, resolver).await
}

pub async fn start_remote_server_with_resolver_and_insecure_opt_in(
    state: Arc<crate::remote::state::RemoteGatewayState>,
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
    state: Arc<crate::remote::state::RemoteGatewayState>,
    port: u16,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::start_loopback_only_remote_server(state, port).await
}

pub async fn start_remote_server_strict_with_resolver(
    state: Arc<crate::remote::state::RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::start_remote_server_strict_with_resolver(state, resolver)
        .await
}
