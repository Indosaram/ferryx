//! Async framed OpenSSH client for remote helper communication and daemon reconnection.

pub use ferryx_daemon_protocol::RemotePid;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashMap;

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

/// Canonical decimal u64 remote ring-buffer cursor.
///
/// Guarantees that remote cursors are validated and preserved as non-negative
/// integers, preventing unvalidated string propagation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RemoteCursor(pub u64);

impl RemoteCursor {
    pub fn as_u64(&self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for RemoteCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::ops::Deref for RemoteCursor {
    type Target = u64;
    fn deref(&self) -> &u64 {
        &self.0
    }
}

impl From<u64> for RemoteCursor {
    fn from(v: u64) -> Self {
        Self(v)
    }
}

impl Serialize for RemoteCursor {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.to_string())
    }
}

impl<'de> Deserialize<'de> for RemoteCursor {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CursorVisitor;
        impl<'de> serde::de::Visitor<'de> for CursorVisitor {
            type Value = RemoteCursor;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("canonical decimal u64 string or non-negative integer")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                let n = v.parse::<u64>().map_err(E::custom)?;
                if n.to_string() != v {
                    return Err(E::custom("cursor string must be canonical decimal u64"));
                }
                Ok(RemoteCursor(n))
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(RemoteCursor(v))
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                if v < 0 {
                    return Err(E::custom("cursor cannot be negative"));
                }
                Ok(RemoteCursor(v as u64))
            }
        }
        deserializer.deserialize_any(CursorVisitor)
    }
}

use std::time::Duration;

pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(15);
