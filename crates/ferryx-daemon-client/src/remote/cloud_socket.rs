//! Raw byte forwarding to a cloud host's own RPC socket, for hosts that are not reachable
//! over SSH at all (`T2` in the plan: every provider whose only channel is the relay).
//!
//! Task 1's spike selected `MODE=A` with `ENGINE=omo`
//! (`.omo/evidence/ferryx-cloud-host-sandbox/task-1-spike-r2.txt`): a forwarded socket carries
//! the RPC protocol intact and a turn finalizes through it, so the verbs run on this Mac
//! against a local socket and the box never executes them.
//!
//! This module is the machine half of that forward. It is deliberately dumb: the route
//! authenticates exactly as the DAG route does, resolves one **fixed** path
//! (`$HOME/.ferryx-cloud/rpc.sock`) and copies bytes both ways. It adds no RPC framing of its
//! own and never accepts a path, a command or an argv from the caller - the whole class of
//! "let the caller name a filesystem object" bugs is excluded by construction rather than
//! filtered.
//!
//! The relay needs no change and none was made: the plaintext ticket routes it serves keep
//! refusing this target (426 `E2E_REQUIRED`, then its own target allow-list), and the
//! end-to-end allocation carries only `{machine_id, session_kind}`, so the public relay never
//! learns this inner path.

/// Socket route a socket-forward ticket may be minted against.
pub use ferryx_remote_core::gateway_targets::SOCKET_FORWARD_TARGET;

/// Capability a host advertises once it can forward its RPC socket.
pub const SOCKET_FORWARD_CAPABILITY: &str = "socket_forward_v1";
