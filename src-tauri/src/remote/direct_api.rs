pub use ferryx_remote_gateway::remote::direct_api::*;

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
    crate::remote::state::RemoteGatewayState,
    axum::http::{header, HeaderMap, StatusCode},
    base64::{engine::general_purpose::STANDARD, Engine as _},
    ferryx_remote_core::direct_lease::{HostLeaseState, HostLeaseWiring},
    std::net::SocketAddr,
    std::path::PathBuf,
    std::sync::Arc,
    std::time::Duration,
};

#[cfg(test)]
#[path = "direct_api_tests.rs"]
mod tests;
