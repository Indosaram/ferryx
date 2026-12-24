//! Async framed OpenSSH client for remote helper communication and daemon reconnection.

pub use ferryx_daemon_protocol::RemotePid;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashMap;
use base64::prelude::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SpawnParams {
    pub project_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
    /// The daemon-held agent integration setting. `Some(false)` tells the helper to give the
    /// pane no agent-state registration, port, or token; absent keeps the helper's default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_integration: Option<bool>,
}
