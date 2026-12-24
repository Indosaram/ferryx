//! Generation-fenced platform observations, separate from the frozen HostView contract.

use crate::remote::machine_protocol::Platform;
use crate::scoped_contracts::Epoch;
use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostPlatformView {
    pub host_id: String,
    pub generation: Epoch,
    pub platform: Platform,
    pub updated_at_ms: u64,
}

pub const PAIRED_HOST_PLATFORM_CAPABILITY: &str = "pairedHostPlatformV1";
