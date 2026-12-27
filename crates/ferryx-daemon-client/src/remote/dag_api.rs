//! Authenticated machine-scope DAG streaming.
//!
//! The journal lives on the machine that runs the agent, so the scan, the watch and
//! the parse happen here and the desktop receives push frames over an already
//! authenticated connection. No client-supplied filesystem path is ever accepted:
//! roots come from this daemon's own workspace catalog.

/// Socket route a DAG ticket may be minted against.
pub use ferryx_remote_core::relay_protocol::DAG_SOCKET_TARGET;

/// Capability a host advertises once it can stream DAG frames.
pub const DAG_STREAM_CAPABILITY: &str = "dagStreamingV1";
