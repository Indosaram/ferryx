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

pub(super) async fn webrtc_offer_handler(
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
    ferryx_remote_direct::webrtc_direct::handle_offer_with_context(ctx, peer, headers, body, enabled)
        .await
}

#[cfg(test)]
#[allow(unused_imports)]
use {
    super::attach_crypto::AttachError,
    super::attach_identity::AttachIdentity,
    super::direct_api::DIRECT_SESSION_LIFETIME,
    super::direct_lease::unix_now_secs,
    super::session_transport::{
        connect_registered_gateway, establish_session, serve_secure_gateway, SessionTransport,
    },
    crate::paired_host::direct::{STUN_BINDING_RESPONSE, STUN_MAGIC_COOKIE},
    axum::http::{header, StatusCode},
    std::collections::HashSet,
    std::net::IpAddr,
    std::time::{Duration, Instant},
    str0m::change::SdpOffer,
    str0m::channel::{ChannelId, Reliability},
    str0m::net::{Protocol, Receive, Transmit},
    str0m::{Candidate, Event, IceConnectionState, IceCreds, Input, Output, Rtc},
    tokio::io::{AsyncRead, AsyncWrite},
    tokio::net::UdpSocket,
    tokio::sync::{broadcast, oneshot, watch},
    tokio::task::JoinSet,
};

#[cfg(test)]
#[path = "webrtc_direct_tests.rs"]
mod tests;
