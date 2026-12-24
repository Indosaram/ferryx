//! Daemon-owned per-host reachability. It travels beside `HostView` in its own struct
//! and event, so the frozen `HostView` wire shape never changes (rolling-handover compat).

use crate::scoped_contracts::Epoch;
use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReachabilityState {
    Checking,
    Online,
    Offline,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostReachability {
    pub host_id: String,
    pub generation: Epoch,
    pub state: ReachabilityState,
    pub checked_at_ms: u64,
    pub last_error: Option<String>,
}

impl HostReachability {
    /// A host nobody has probed yet for this generation.
    pub fn checking(host_id: String, generation: Epoch) -> Self {
        Self {
            host_id,
            generation,
            state: ReachabilityState::Checking,
            checked_at_ms: 0,
            last_error: None,
        }
    }
}

/// Daemon capability that gates `DaemonRequest::PairedHostReachabilityList`.
pub const PAIRED_HOST_REACHABILITY_CAPABILITY: &str = "pairedHostReachabilityV1";
