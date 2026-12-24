//! Same-target remote terminal runtime. SSH child ownership remains in `ssh::bridge`.

use crate::scoped_contracts::TargetRef;
use crate::ssh::bridge::*;
use crate::ssh::helper_setup::HelperLocation;
use crate::ssh::runtime::RemoteEnvironment;
use crate::ssh::SshHost;
pub use ferryx_terminal::{RemoteFailure, RemoteFailureKind};
use serde::Deserialize;
use serde::Serialize;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSessionConfig {
    pub host: SshHost,
    pub environment: RemoteEnvironment,
    pub helper: HelperLocation,
    pub project_id: String,
    pub project_path: String,
    pub worktree: Option<String>,
    /// Opaque launcher identity; never interpreted as an agent resume command.
    pub agent_identity: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSessionDescriptor {
    pub backend_session_id: String,
    pub target: TargetRef,
    pub config: RemoteSessionConfig,
    pub client_request_id: String,
    pub remote_cursor: RemoteCursor,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoteConnectionState {
    Connected,
    Reconnecting,
    Disconnected,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteReplayGap {
    pub requested_after_cursor: RemoteCursor,
    pub available_from_cursor: RemoteCursor,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSessionDetails {
    pub descriptor: RemoteSessionDescriptor,
    pub state: RemoteConnectionState,
    pub generation: u64,
    pub attempts: u32,
    pub failure: Option<RemoteFailure>,
    pub replay_gap: Option<RemoteReplayGap>,
    pub pid: Option<RemotePid>,
}

#[cfg(feature = "local-split-qa")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransportQaOwnerEvent {
    pub sequence: u64,
    pub operation: String,
    pub outcome: String,
    pub backend_session_id: String,
    pub target: TargetRef,
    pub generation: Option<u64>,
}

pub const INPUT_QUEUE_TIMEOUT: Duration = Duration::from_secs(5);
