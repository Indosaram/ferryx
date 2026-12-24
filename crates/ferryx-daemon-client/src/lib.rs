//! The daemon's request/response enums, framing and every payload they carry, above the transport
//! crate. `ferryx` re-exports each module's items at their old paths.

pub mod agent_control;
pub mod agent_transcript;
pub mod daemon;
pub mod dag;
pub mod hub_runtime;
pub mod ipc;
pub mod paired_host;
pub mod remote;
pub mod session;
pub mod ssh;
pub mod terminal;
pub mod vault;
pub mod worktree;

pub use ferryx_foundation::scoped_contracts;
