pub use ferryx_remote_gateway::remote::webrtc_direct::*;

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
    crate::remote::state::RemoteGatewayState,
    axum::http::{header, HeaderMap, StatusCode},
    std::collections::HashSet,
    std::net::{IpAddr, SocketAddr},
    std::sync::Arc,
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
