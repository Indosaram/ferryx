//! The origins a host publishes for itself, beside the relay.
use serde::{Deserialize, Serialize};

/// A route by which a host's gateway can be reached without the relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PublishedOriginKind {
    Lan,
    Tailscale,
    Direct,
    SshForward,
}

/// One candidate origin published by the host itself, with the moment it was observed.
///
/// `observed_at` is an opaque marker from the publishing side; a client uses it only to prefer
/// the freshest record of the same origin, never to judge reachability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishedOrigin {
    pub kind: PublishedOriginKind,
    pub origin: String,
    pub observed_at: u64,
}
