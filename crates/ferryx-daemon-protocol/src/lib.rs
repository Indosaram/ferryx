//! The daemon's wire protocol below the server: the frozen control-v1 channel, the runtime
//! manifest, tunnel messages and the data-protocol models that need no backend types.
//! `ferryx` re-exports these under `daemon` and `ssh`.

pub mod browser_registry;
pub mod browser_sync;
pub mod control;
pub mod manifest;
pub mod protocol;
pub mod tunnel;
pub use protocol::*;

use serde::{Deserialize, Serialize};

/// Remote process identifier on the SSH host.
///
/// Intentionally isolated: must NEVER be exposed or converted as a local POSIX
/// pid or signal target. Remote lifecycle must be controlled exclusively via
/// framed helper RPC (`pty.stop`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RemotePid(pub u32);

impl RemotePid {
    pub fn as_u32(&self) -> u32 {
        self.0
    }
}

impl std::fmt::Display for RemotePid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
