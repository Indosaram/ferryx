//! The home relay facts a client and a machine exchange.

use serde::{Deserialize, Serialize};

/// What a client learns about a machine's home. Responses flatten an `Option` of it, so both
/// fields are absent for a machine on the canonical relay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeRelay {
    pub home_origin: String,
    pub route_epoch: u64,
}

/// Whether new sessions may go to a machine's home node or only over its directory channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HomeRelayState {
    Home,
    Fallback,
}
