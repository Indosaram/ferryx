//! Revocation broadcast hub mapping master revokes to [`super::VaultRevokeV1`] frames
//! and live subscribers applying revocations into [`super::RemoteVaultBroker`].

use std::sync::Arc;

use futures_util::{Stream, StreamExt};
use tokio::sync::broadcast;
use uuid::Uuid;

use super::{RemoteLeaseError, RemoteVaultBroker, VaultRevokeV1};

const REVOCATION_CHANNEL_CAPACITY: usize = 64;
const MAX_REVOCATION_LINE_BYTES: usize = 16 * 1024;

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

/// Drives live revocations from a master broadcast receiver into `broker`.
///
/// If the receiver lags and misses frames, fails closed by applying [`VaultRevokeV1::all`].
pub async fn run_revocation_receiver(
    broker: Arc<RemoteVaultBroker>,
    mut rx: broadcast::Receiver<VaultRevokeV1>,
) {
    loop {
        match rx.recv().await {
            Ok(revoke) => {
                broker.apply_revoke(&revoke);
            }
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(skipped, "Remote vault revocation subscriber lagged; revoking all");
                broker.apply_revoke(&VaultRevokeV1::all());
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

/// Consumes an NDJSON stream of [`VaultRevokeV1`] frames (from `GET /api/v1/vault/revocations`)
/// and applies each revocation live to `broker`.
///
/// Malformed or oversized frames fail closed by revoking all cached grants before returning an error.
///
/// # Errors
/// Returns [`RemoteLeaseError::BrokerUnavailable`] on transport error or
/// [`RemoteLeaseError::InvalidRequest`] on malformed/oversized frames.
pub async fn run_revocation_ndjson_stream<S, E>(
    broker: Arc<RemoteVaultBroker>,
    stream: S,
) -> Result<(), RemoteLeaseError>
where
    S: Stream<Item = Result<bytes::Bytes, E>>,
    E: std::fmt::Display,
{
    let mut stream = std::pin::pin!(stream);
    let mut buffer = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| {
            tracing::warn!(%error, "Vault revocation stream interrupted");
            RemoteLeaseError::BrokerUnavailable
        })?;
        buffer.extend_from_slice(&chunk);
        while let Some(newline) = buffer.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = buffer.drain(..=newline).collect();
            apply_ndjson_line(&broker, &line)?;
        }
        if buffer.len() > MAX_REVOCATION_LINE_BYTES {
            broker.apply_revoke(&VaultRevokeV1::all());
            return Err(RemoteLeaseError::InvalidRequest(
                "revocation frame exceeds size limit".to_owned(),
            ));
        }
    }
    if !buffer.is_empty() {
        apply_ndjson_line(&broker, &buffer)?;
    }
    Ok(())
}

fn apply_ndjson_line(
    broker: &RemoteVaultBroker,
    raw_line: &[u8],
) -> Result<(), RemoteLeaseError> {
    let trimmed = raw_line.trim_ascii();
    if trimmed.is_empty() {
        return Ok(());
    }
    let revoke: VaultRevokeV1 = serde_json::from_slice(trimmed).map_err(|error| {
        tracing::warn!(%error, "Malformed vault revocation frame; revoking all");
        broker.apply_revoke(&VaultRevokeV1::all());
        RemoteLeaseError::InvalidRequest("malformed revocation frame".to_owned())
    })?;
    broker.apply_revoke(&revoke);
    Ok(())
}
