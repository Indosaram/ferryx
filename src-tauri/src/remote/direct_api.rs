//! Thin [`RemoteGatewayState`] adapter over [`ferryx_remote_direct::direct_api`].

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use ferryx_paired_host::direct::LoopbackPeerRegistry;
use ferryx_remote_core::auth::{AuthManager, DeviceInfo, MachineIdentity};
use ferryx_remote_core::direct_lease::{HostLeaseState, HostLeaseWiring};
use ferryx_remote_core::session_transport::AttachPeerRegistry;

use crate::remote::state::RemoteGatewayState;
use crate::remote::webrtc_direct::WebRtcDirectManager;

pub use ferryx_remote_direct::direct_api::*;
pub use ferryx_remote_direct::DirectGatewayContext;

#[async_trait::async_trait]
impl DirectGatewayContext for RemoteGatewayState {
    async fn authenticate_machine_request(
        &self,
        headers: &HeaderMap,
    ) -> Result<DeviceInfo, Box<Response>> {
        super::server::authenticate_machine_request_async(self, headers).await
    }

    async fn load_gateway_identity(&self) -> Result<MachineIdentity, Box<Response>> {
        #[cfg(test)]
        let probe = self.identity_probe.read().clone();
        let dir = self.identity_dir.clone();
        crate::ipc::run_blocking(move || {
            #[cfg(test)]
            if let Some(probe) = probe {
                probe();
            }
            let dir = match dir {
                Some(dir) => dir,
                None => crate::remote::auth::canonical_identity_dir()
                    .map_err(crate::ipc::IpcError::internal)?,
            };
            crate::remote::auth::load_or_generate_machine_identity(&dir)
                .map_err(crate::ipc::IpcError::internal)
        })
        .await
        .map_err(|_| {
            Box::new(ferryx_remote_core::machine_http::machine_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "MACHINE_SERVICE_UNAVAILABLE",
            ))
        })
    }

    fn local_gateway_addr(&self) -> Option<SocketAddr> {
        local_gateway_addr(self)
    }

    fn identity_dir(&self) -> Option<PathBuf> {
        self.identity_dir.clone()
    }

    fn host_lease_required(&self) -> bool {
        RemoteGatewayState::host_lease_required(self)
    }

    fn begin_host_lease_wiring(&self) -> bool {
        RemoteGatewayState::begin_host_lease_wiring(self)
    }

    fn set_host_lease_required(&self, required: bool) {
        RemoteGatewayState::set_host_lease_required(self, required)
    }

    fn host_lease(&self) -> &Arc<HostLeaseState> {
        &self.host_lease
    }

    fn webrtc_direct(&self) -> &Arc<WebRtcDirectManager> {
        &self.webrtc_direct
    }

    fn direct_datagram_peers(&self) -> &Arc<LoopbackPeerRegistry> {
        &self.direct_datagram_peers
    }

    fn attach_peers(&self) -> &Arc<AttachPeerRegistry> {
        &self.attach_peers
    }

    fn auth_manager(&self) -> &Arc<AuthManager> {
        &self.auth_manager
    }
}

pub(crate) fn start_account_lease_gate(
    state: &Arc<RemoteGatewayState>,
    manager: Arc<DirectHostManager>,
    wiring: HostLeaseWiring,
) {
    let ctx: Arc<dyn DirectGatewayContext> = Arc::clone(state) as Arc<dyn DirectGatewayContext>;
    ferryx_remote_direct::direct_api::start_account_lease_gate_with_context(&ctx, manager, wiring);
}

pub(super) async fn direct_offer_handler(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let manager = global_manager();
    handle_offer(state, &headers, &body, &manager).await
}

/// Loopback gateway listener the bridge dials; never a remote-supplied address.
pub(super) fn local_gateway_addr(state: &RemoteGatewayState) -> Option<SocketAddr> {
    let bound = state.bound_address.read().clone()?;
    let addr: SocketAddr = bound.parse().ok()?;
    (addr.ip().is_loopback() && addr.port() != 0).then_some(addr)
}

pub async fn handle_offer(
    state: Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    body: &[u8],
    manager: &DirectHostManager,
) -> Response {
    let ctx: Arc<dyn DirectGatewayContext> = state;
    ferryx_remote_direct::direct_api::handle_offer_with_context(ctx, headers, body, manager).await
}

#[cfg(test)]
#[allow(unused_imports)]
use {
    super::server::machine_error,
    crate::paired_host::direct::{generate_ephemeral_cert, DirectConnectionAnswer, NatClass},
    crate::paired_host::direct_connect::{DIRECT_CAPACITY_CODE, DIRECT_SYMMETRIC_NAT_CODE},
    crate::paired_host::direct_metrics::{DirectFailureReason, DirectSide},
    crate::paired_host::direct_trust::{trusted_key, DirectTrustStore},
    crate::paired_host::direct_wire::{
        DirectAnswerEnvelope, DirectAnswerEnvelopeV2, DirectAnswerV2, DirectOfferEnvelope,
        DirectOfferEnvelopeV2, DIRECT_NAT_CLASS_CAPABILITY, DIRECT_OFFER_V2_CAPABILITY,
        MAX_DIRECT_BODY_BYTES,
    },
    crate::remote::auth::{DeviceAccessScope, DevicePermission},
    axum::http::header,
    base64::{engine::general_purpose::STANDARD, Engine as _},
    std::time::Duration,
};

#[cfg(test)]
#[path = "direct_api_tests.rs"]
mod tests;
