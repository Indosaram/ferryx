//! Desktop daemon reverse tunnel client.
//!
//! Counterpart to [`crate::remote::relay_server`]: this is the piece that
//! runs *on the desktop daemon*. It holds a long-lived outbound WebSocket
//! connection to a `ferryx-relay` instance's `/tunnel/control` endpoint,
//! authenticated with the daemon's Machine Token. Whenever the relay
//! notifies it of an incoming session (a remote client wants to attach),
//! it opens a second WebSocket to `/tunnel/data/:session_id` and proxies
//! frames between that socket and the local loopback gateway that Ferryx
//! serves at the address supplied by the gateway runtime.
//!
//! The control connection is expected to stay up for the lifetime of the
//! daemon process; if it drops (relay restart, network blip, ...) the
//! client reconnects automatically with exponential backoff.

use ferryx_remote_core::home_relay::HomeRelayState;

/// Control-link history for this client lifetime. Times are Unix milliseconds.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RelayControlHealth {
    /// Reconnection attempts, excluding the initial connection attempt.
    pub relay_reconnect_count: u64,
    pub relay_last_disconnect_at: Option<u64>,
    pub relay_last_error: Option<String>,
    pub relay_connected_since: Option<u64>,
    /// The machine's home relay node and the epoch of that route; absent without a route.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_home_node: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_route_epoch: Option<u64>,
    /// Whether the home serves this machine under that epoch; absent until that is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_home_state: Option<HomeRelayState>,
}
