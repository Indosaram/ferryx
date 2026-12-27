//! Thin [`RemoteGatewayState`] adapter over [`ferryx_remote_direct::webrtc_direct`].

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, State};
use axum::http::HeaderMap;
use axum::response::Response;

use crate::remote::direct_api::DirectGatewayContext;
use crate::remote::state::RemoteGatewayState;

pub use ferryx_remote_direct::webrtc_direct::*;

pub async fn webrtc_offer_handler(
    State(state): State<Arc<RemoteGatewayState>>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let peer = peer.map(|axum::Extension(ConnectInfo(addr))| addr);
    handle_offer(state, peer, &headers, &body, webrtc_direct_enabled()).await
}

pub async fn handle_offer(
    state: Arc<RemoteGatewayState>,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    body: &[u8],
    enabled: bool,
) -> Response {
    let ctx: Arc<dyn DirectGatewayContext> = state;
    ferryx_remote_direct::webrtc_direct::handle_offer_with_context(
        ctx, peer, headers, body, enabled,
    )
    .await
}
