//! Terminal input sequence authority (A13): which sequenced remote keystrokes reached the PTY.
//!
//! A client that negotiated `inputAckV1` numbers every `RemoteWrite` within an input stream
//! identified by [`InputStreamKey`] and sends the SHA-256 of the payload. The host admits each
//! sequence exactly once, remembers the digests of the last [`MAX_DEDUP_RING_LEN`] sequences, and
//! answers with an `InputAck { accepted_seq, committed_seq }`:
//!
//! - `accepted_seq` is the highest contiguous sequence validated and queued for the pane's writer.
//! - `committed_seq` is the highest contiguous sequence whose PTY write returned with every byte
//!   written. It never moves before that, and never on a partial write.
//!
//! The stream key is independent of the WebSocket `generation`: a replay over a new socket of a
//! frame whose ACK was lost is recognised by `(seq, digest)` and acknowledged without a second PTY
//! write. `generation` keeps fencing stale sockets only. A write whose outcome cannot be known (a
//! partial write, an I/O error, a timeout, or a crash between start and completion) marks the
//! epoch ambiguous; the client is told `InputReset(writeOutcomeUnknown)` and moves to the next
//! epoch instead of re-sending bytes that may already have reached the program.
//!
//! Semantics follow `crates/fxsh/src/messages.rs` (`WriteInput` / `InputAck` / `EpochState`)
//! without linking it. Older clients send `RemoteWrite` without `input_seq`; [`route_remote_write`]
//! hands those back unchanged for the existing generation-fenced write path.

use serde::Deserialize;
use serde::Serialize;

/// `CompanionState.input_dedup` keys owned by this module start with this prefix and continue
/// with the JSON of the [`InputStreamKey`]; rows under other keys are left alone.
pub const SNAPSHOT_KEY_PREFIX: &str = "inputAckV1:";

/// The authority over one input stream. `pty_incarnation` is the PTY's incarnation string as the
/// wire carries it (`RemoteWrite.ptyIncarnation`, `PtySession::incarnation`); the socket
/// `generation` is deliberately not part of it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InputStreamKey {
    pub client_instance_id: String,
    pub backend_session_id: String,
    pub pty_incarnation: String,
    pub input_epoch: u64,
}

impl InputStreamKey {
    pub fn client_session(&self) -> (String, String) {
        (
            self.client_instance_id.clone(),
            self.backend_session_id.clone(),
        )
    }

    pub fn snapshot_key(&self) -> String {
        let json = serde_json::to_string(self).expect("InputStreamKey serializes to JSON");
        format!("{SNAPSHOT_KEY_PREFIX}{json}")
    }

    pub fn from_snapshot_key(key: &str) -> Option<Self> {
        serde_json::from_str(key.strip_prefix(SNAPSHOT_KEY_PREFIX)?).ok()
    }
}
