//! Revocation broadcast hub mapping master revokes to [`super::VaultRevokeV1`] frames
//! and live subscribers applying revocations into [`super::RemoteVaultBroker`].

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[cfg(test)]
use futures_util::{Stream, StreamExt};
use tokio::sync::broadcast;
use uuid::Uuid;

use super::VaultRevokeV1;
#[cfg(test)]
use super::{RemoteLeaseError, RemoteVaultBroker};

const REVOCATION_CHANNEL_CAPACITY: usize = 64;
// Only the NDJSON consumer below enforces this bound; the live server stream is bounded by
// its own frame size.
#[cfg(test)]
pub(crate) const MAX_REVOCATION_LINE_BYTES: usize = 16 * 1024;
/// Frames retained for a polling remote. A remote further behind than this is told to revoke all.
pub const REVOCATION_RING_CAPACITY: usize = 256;

/// Fan-out bus carrying [`VaultRevokeV1`] from master revoke actions to connected remotes.
#[derive(Clone, Debug)]
pub struct RemoteLeaseRevocationHub {
    sender: broadcast::Sender<VaultRevokeV1>,
    ring: Arc<Mutex<RevocationRing>>,
}

#[derive(Debug)]
struct RevocationRing {
    seq: u64,
    frames: VecDeque<(u64, VaultRevokeV1)>,
    /// Identifies this ring. A remote that presents a cursor from an earlier ring is truncated,
    /// because the frames it missed are gone.
    epoch: Uuid,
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
        Self {
            sender,
            ring: Arc::new(Mutex::new(RevocationRing {
                seq: 0,
                frames: VecDeque::new(),
                epoch: Uuid::new_v4(),
            })),
        }
    }

    /// Broadcasts one revocation to every connected remote subscriber.
    /// Returns the number of live subscribers notified.
    pub fn broadcast(&self, revoke: VaultRevokeV1) -> usize {
        {
            let mut ring = self
                .ring
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ring.seq = ring.seq.saturating_add(1);
            let seq = ring.seq;
            ring.frames.push_back((seq, revoke.clone()));
            while ring.frames.len() > REVOCATION_RING_CAPACITY {
                ring.frames.pop_front();
            }
        }
        self.sender.send(revoke).unwrap_or(0)
    }

    /// Subscribes a remote transport link to future master revocations.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<VaultRevokeV1> {
        self.sender.subscribe()
    }

    /// Frames after `after`, for a paired remote that cannot hold the live stream open.
    ///
    /// `truncated` reports that frames were dropped between `after` and the oldest retained
    /// frame, so the caller must fail closed and revoke everything.
    #[must_use]
    pub fn since(&self, after: u64) -> RevocationPage {
        self.since_in_epoch(after, None)
    }

    /// Same as [`Self::since`], for a caller that reports the ring epoch it last saw.
    #[must_use]
    pub fn since_in_epoch(&self, after: u64, epoch: Option<&str>) -> RevocationPage {
        let ring = self
            .ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let oldest = ring.frames.front().map_or(ring.seq, |(seq, _)| *seq);
        let epoch_text = ring.epoch.to_string();
        // A cursor from another ring, or one that runs past what this ring has issued, means the
        // master restarted or handed over and this remote missed frames it can never fetch.
        let stale_epoch = epoch.is_some_and(|seen| seen != epoch_text);
        let ahead_of_ring = after > ring.seq;
        let truncated = stale_epoch || ahead_of_ring || after.saturating_add(1) < oldest;
        RevocationPage {
            seq: ring.seq,
            epoch: epoch_text,
            truncated,
            frames: ring
                .frames
                .iter()
                .filter(|(seq, _)| *seq > after)
                .map(|(seq, revoke)| RevocationFrame {
                    seq: *seq,
                    revoke: revoke.clone(),
                })
                .collect(),
        }
    }
}

/// One revocation plus the sequence number that orders it.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevocationFrame {
    pub seq: u64,
    pub revoke: VaultRevokeV1,
}

/// Answer to one revocation poll.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevocationPage {
    pub seq: u64,
    /// Ring identity. A client echoes it back so a reset is detectable rather than silent.
    pub epoch: String,
    pub truncated: bool,
    pub frames: Vec<RevocationFrame>,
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

/// Consumes an NDJSON stream of [`VaultRevokeV1`] frames (from `GET /api/v1/vault/revocations`)
/// and applies each revocation live to `broker`.
///
/// Malformed or oversized frames fail closed by revoking all cached grants before returning an error.
///
/// # Errors
/// Returns [`RemoteLeaseError::BrokerUnavailable`] on transport error or
/// [`RemoteLeaseError::InvalidRequest`] on malformed/oversized frames.
#[cfg(test)]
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

#[cfg(test)]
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
