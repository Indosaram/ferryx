//! Daemon relay transport, deliberately independent of the SSH helper runtime.
//! The owner drives receive and keepalive; no task, process or PTY is spawned here.

use crate::remote::machine_protocol as m;
use crate::scoped_contracts::Epoch;
use serde::Deserialize;
use serde::Serialize;

/// Credential-free durable identity. Local output cursors are never remote cursors.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Descriptor {
    pub host_id: String,
    pub generation: Epoch,
    pub target: m::RemoteTerminalTarget,
    pub after_sequence: Option<Epoch>,
}

#[cfg(feature = "local-split-qa")]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedRouteReceipt {
    pub selected: String,
    pub websocket: bool,
    pub target: m::RemoteTerminalTarget,
    pub generation: Option<Epoch>,
    pub direct_epoch: Option<u64>,
    pub loopback: bool,
    pub after_sequence: Option<Epoch>,
}
