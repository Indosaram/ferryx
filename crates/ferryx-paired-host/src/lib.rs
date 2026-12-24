//! The paired-host core below the backend: the direct QUIC path (wire, punching, routes,
//! metrics, connection attempts) and candidate path selection. `ferryx`'s `paired_host`
//! re-exports these modules.

pub mod direct;
pub mod direct_connect;
pub mod direct_metrics;
pub mod direct_route;
pub mod direct_wire;
pub mod path_select;
mod published_origin;
pub mod route_view;

pub use published_origin::{PublishedOrigin, PublishedOriginKind};
