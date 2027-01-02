//! Thin [`RemoteGatewayState`] adapter over [`ferryx_remote_rd_gateway`].

use std::net::SocketAddr;
use std::sync::Arc;

use axum::http::HeaderMap;
use axum::Router;
use ferryx_paired_host::direct::datagram::DirectDatagramPeer;
use ferryx_remote_core::auth::DeviceInfo;

use crate::remote::state::RemoteGatewayState;

pub use ferryx_remote_rd_gateway::*;

#[async_trait::async_trait]
impl RdGatewayAuth for RemoteGatewayState {
    fn extract_token(&self, headers: &HeaderMap) -> Option<String> {
        super::server::extract_token(headers)
    }

    async fn validate_token(&self, token: &str) -> Result<DeviceInfo, ()> {
        self.auth_manager
            .validate_token_async(token)
            .await
            .map_err(|_| ())
    }

    fn device_revocation(&self, device_id: &str) -> Result<tokio::sync::watch::Receiver<bool>, ()> {
        self.auth_manager
            .device_revocation(device_id)
            .map_err(|_| ())
    }

    fn remote_desktop(&self) -> &Arc<RemoteDesktopHost> {
        &self.remote_desktop
    }

    fn lookup_direct_datagram_peer(&self, peer_addr: &SocketAddr) -> Option<DirectDatagramPeer> {
        self.direct_datagram_peers.lookup(peer_addr)
    }

    fn relayed_device_key(&self, peer_addr: &SocketAddr) -> Option<[u8; 32]> {
        let gateway = super::direct_api::local_gateway_addr(self)?;
        self.attach_peers.relayed_device_key(*peer_addr, gateway)
    }
}

/// The remote desktop gateway routes, merged into the daemon gateway router.
pub fn router(state: Arc<RemoteGatewayState>) -> Router {
    ferryx_remote_rd_gateway::router_with_auth(state)
}
