//! Direct peer-to-peer connectivity below the remote gateway: QUIC direct offer/answer
//! negotiation and host bridge tasks, WebRTC DataChannel direct sessions, and Tailscale peer
//! discovery and verification. `ferryx`'s `remote::{direct_api, webrtc_direct, discovery}`
//! re-export and adapt these modules.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use ferryx_paired_host::direct::LoopbackPeerRegistry;
use ferryx_remote_core::auth::{AuthManager, DeviceInfo, MachineIdentity};
use ferryx_remote_core::direct_lease::HostLeaseState;
use ferryx_remote_core::session_transport::AttachPeerRegistry;

pub mod direct_api;
pub mod discovery;
pub mod tailscale_ssh_sync;
pub mod webrtc_direct;

/// Boxed refusal response kept pointer-sized in `Result<_, Refusal>`.
#[derive(Debug)]
pub struct Refusal(pub Box<Response>);

impl From<Response> for Refusal {
    fn from(response: Response) -> Self {
        Self(Box::new(response))
    }
}

impl From<Box<Response>> for Refusal {
    fn from(response: Box<Response>) -> Self {
        Self(response)
    }
}

impl From<Refusal> for Response {
    fn from(refusal: Refusal) -> Self {
        *refusal.0
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        *self.0
    }
}

/// Gateway seam consumed by [`direct_api`] and [`webrtc_direct`] so direct offer negotiation
/// stays decoupled from `RemoteGatewayState`.
#[async_trait::async_trait]
pub trait DirectGatewayContext: Send + Sync {
    async fn authenticate_machine_request(
        &self,
        headers: &HeaderMap,
    ) -> Result<DeviceInfo, Box<Response>>;
    async fn load_gateway_identity(&self) -> Result<MachineIdentity, Box<Response>>;
    fn local_gateway_addr(&self) -> Option<SocketAddr>;
    fn identity_dir(&self) -> Option<PathBuf>;
    fn host_lease_required(&self) -> bool;
    fn begin_host_lease_wiring(&self) -> bool;
    fn set_host_lease_required(&self, required: bool);
    fn host_lease(&self) -> &Arc<HostLeaseState>;
    fn webrtc_direct(&self) -> &Arc<webrtc_direct::WebRtcDirectManager>;
    fn direct_datagram_peers(&self) -> &Arc<LoopbackPeerRegistry>;
    fn attach_peers(&self) -> &Arc<AttachPeerRegistry>;
    fn auth_manager(&self) -> &Arc<AuthManager>;
}
