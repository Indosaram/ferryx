//! Revocation broadcast hub mapping master revokes to [`super::VaultRevokeV1`] frames.

use tokio::sync::broadcast;
use uuid::Uuid;

use super::VaultRevokeV1;

const REVOCATION_CHANNEL_CAPACITY: usize = 64;

/// Fan-out bus carrying [`VaultRevokeV1`] from master revoke actions to connected remotes.
#[derive(Clone, Debug)]
pub struct RemoteLeaseRevocationHub {
    sender: broadcast::Sender<VaultRevokeV1>,
}

impl Default for RemoteLeaseRevocationHub {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteLeaseRevocationHub {
    #[must_use]
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(REVOCATION_CHANNEL_CAPACITY);
        Self { sender }
    }

    /// Broadcasts one revocation to every connected remote subscriber.
    /// Returns the number of live subscribers notified.
    pub fn broadcast(&self, revoke: VaultRevokeV1) -> usize {
        self.sender.send(revoke).unwrap_or(0)
    }

    /// Subscribes a remote transport link to future master revocations.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<VaultRevokeV1> {
        self.sender.subscribe()
    }
}

/// Maps a broker owner `"revoke"` IPC operation into a [`VaultRevokeV1`] broadcast payload.
#[must_use]
pub fn revoke_from_owner_op(op: &serde_json::Value) -> Option<VaultRevokeV1> {
    if op.get("method").and_then(serde_json::Value::as_str) != Some("revoke") {
        return None;
    }
    let params = op.get("params")?;
    let target = params.get("target").and_then(serde_json::Value::as_str)?;
    match target {
        "all" => Some(VaultRevokeV1 {
            lease_id: None,
            principal: None,
            item_id: None,
            revoke_all: true,
        }),
        "lease" => {
            let lease_id = params
                .get("lease_id")
                .and_then(serde_json::Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok())?;
            Some(VaultRevokeV1 {
                lease_id: Some(lease_id),
                principal: None,
                item_id: None,
                revoke_all: false,
            })
        }
        "principal" => {
            let principal = params
                .get("principal")
                .and_then(serde_json::Value::as_str)?
                .to_owned();
            Some(VaultRevokeV1 {
                lease_id: None,
                principal: Some(principal),
                item_id: None,
                revoke_all: false,
            })
        }
        "item" => {
            let item_id = params
                .get("id")
                .and_then(serde_json::Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok())?;
            Some(VaultRevokeV1 {
                lease_id: None,
                principal: None,
                item_id: Some(item_id),
                revoke_all: false,
            })
        }
        _ => None,
    }
}
