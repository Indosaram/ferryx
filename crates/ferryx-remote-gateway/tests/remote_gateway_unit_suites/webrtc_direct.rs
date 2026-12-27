//! The scope the webrtc_direct suite resolves through `super::*`.

pub use ferryx_remote_gateway::remote::webrtc_direct::*;

#[allow(unused_imports)]
use {
    crate::paired_host::direct::{STUN_BINDING_RESPONSE, STUN_MAGIC_COOKIE},
    crate::remote::attach_crypto::AttachError,
    crate::remote::attach_identity::AttachIdentity,
    crate::remote::direct_api::DIRECT_SESSION_LIFETIME,
    crate::remote::direct_lease::unix_now_secs,
    crate::remote::session_transport::{
        connect_registered_gateway, establish_session, serve_secure_gateway, SessionTransport,
    },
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

#[path = "webrtc_direct_tests.rs"]
mod tests;
