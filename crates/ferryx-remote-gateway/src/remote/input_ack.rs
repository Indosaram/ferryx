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

use std::collections::{BTreeMap, HashMap, VecDeque};

use sha2::{Digest, Sha256};

use super::companion_state::{CompanionStateError, CompanionStateStore, InputDedupSnapshot};
use super::protocol::{ClientControlMessage, ServerControlMessage};
pub use ferryx_daemon_client::remote::input_ack::InputStreamKey;
use ferryx_daemon_client::remote::input_ack::SNAPSHOT_KEY_PREFIX;

/// Sequences whose payload digest the host remembers per stream.
pub const MAX_DEDUP_RING_LEN: usize = 1_024;
/// Admitted but not yet committed bytes per stream before admission answers `Backpressure`.
pub const MAX_INFLIGHT_INPUT_BYTES: usize = 256 * 1024;
/// Admitted but not yet committed frames per stream before admission answers `Backpressure`.
pub const MAX_INFLIGHT_INPUT_FRAMES: usize = 1_024;

const FIELD_ACCEPTED: &str = "acceptedSeq";
const FIELD_COMMITTED: &str = "committedSeq";
const FIELD_WRITE_IN_FLIGHT: &str = "writeInFlightSeq";
const FIELD_AMBIGUOUS: &str = "ambiguous";
/// Digest rows are `digest:<seq>:<lowercase hex sha256>` mapped to the sequence.
const DIGEST_FIELD_PREFIX: &str = "digest:";

/// Per-stream sequencing state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputStreamState {
    pub accepted_seq: u64,
    pub committed_seq: u64,
    pub pending_bytes: usize,
    pub pending_frames: usize,
    /// `(seq, sha256(payload))` of the last [`MAX_DEDUP_RING_LEN`] admitted sequences, contiguous
    /// and ascending.
    pub digest_ring: VecDeque<(u64, [u8; 32])>,
    /// The sequence whose PTY write started and has not reported its outcome yet.
    pub write_in_flight_seq: Option<u64>,
    /// A write outcome in this epoch is unknown; nothing more is admitted or written in it.
    pub ambiguous: bool,
    /// A frame of this epoch was refused by the input fence. Nothing past `accepted_seq` is
    /// admitted in it again, so a replay cannot run a refused keystroke later.
    pub refused: bool,
    /// Byte length of every admitted, uncommitted sequence in admission order, so a completion
    /// that wrote fewer bytes is recognised as partial.
    queued: VecDeque<(u64, usize)>,
}

impl InputStreamState {
    fn ack(&self) -> InputAck {
        InputAck {
            accepted_seq: self.accepted_seq,
            committed_seq: self.committed_seq,
        }
    }

    fn digest_of(&self, seq: u64) -> Option<&[u8; 32]> {
        let first = self.digest_ring.front()?.0;
        let index = usize::try_from(seq.checked_sub(first)?).ok()?;
        self.digest_ring
            .get(index)
            .filter(|(stored, _)| *stored == seq)
            .map(|(_, digest)| digest)
    }

    /// Forgets queued frames; their bytes never reach the PTY.
    fn drop_pending(&mut self) {
        self.queued.clear();
        self.pending_bytes = 0;
        self.pending_frames = 0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputAck {
    pub accepted_seq: u64,
    pub committed_seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputResetReason {
    /// The client's stream names an older PTY incarnation than the live one.
    IncarnationChanged,
    /// Whether some admitted bytes reached the PTY cannot be known.
    WriteOutcomeUnknown,
    /// A replayed sequence is older than the dedup ring, so it cannot be matched safely.
    SequenceOutsideDedupWindow,
    /// The client is still on an epoch this host already moved past.
    StaleEpoch,
    /// The input fence refused a frame of this epoch; its bytes were never written.
    InputRefused,
}

impl InputResetReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::IncarnationChanged => "incarnationChanged",
            Self::WriteOutcomeUnknown => "writeOutcomeUnknown",
            Self::SequenceOutsideDedupWindow => "sequenceOutsideDedupWindow",
            Self::StaleEpoch => "staleEpoch",
            Self::InputRefused => "inputRefused",
        }
    }
}

/// The client discards (or, for `WriteOutcomeUnknown`, holds as unknown) its unacknowledged input
/// and continues at `next_epoch`, sequence 1, on `pty_incarnation`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputReset {
    pub pty_incarnation: String,
    pub next_epoch: u64,
    pub reason: InputResetReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputRejectReason {
    /// `payload_sha256` is not the SHA-256 of the payload.
    InvalidDigest,
    /// A known sequence arrived again with different bytes.
    InputSeqDigestMismatch,
    /// A sequence skipped ahead of the next expected one.
    OutOfOrderGap { expected: u64 },
    /// Sequences start at 1.
    InvalidSequence,
    /// One frame alone exceeds the in-flight byte bound, so it could never be admitted.
    PayloadTooLarge { max: usize },
    /// `input_seq` was sent without the rest of the stream identity.
    MissingInputIdentity,
}

impl InputRejectReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidDigest => "invalidDigest",
            Self::InputSeqDigestMismatch => "inputSeqDigestMismatch",
            Self::OutOfOrderGap { .. } => "outOfOrderGap",
            Self::InvalidSequence => "invalidSequence",
            Self::PayloadTooLarge { .. } => "payloadTooLarge",
            Self::MissingInputIdentity => "missingInputIdentity",
        }
    }
}

/// What the caller does with one sequenced frame. Only `Admit` queues bytes for the PTY.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputDecision {
    /// Queue the payload for the pane's writer, then send the ACK.
    Admit {
        ack: InputAck,
    },
    /// Already written: re-send the ACK, write nothing.
    DuplicateAlreadyCommitted {
        accepted_seq: u64,
        committed_seq: u64,
    },
    /// Already queued: re-send the ACK, queue nothing.
    DuplicateInFlight {
        accepted_seq: u64,
        committed_seq: u64,
    },
    /// Nothing was admitted; the client retries the same sequence after a later ACK.
    Backpressure {
        accepted_seq: u64,
        committed_seq: u64,
    },
    Reject(InputRejectReason),
    Reset(InputReset),
}

/// Outcome of a write the pane's writer reports through [`InputAckAuthority::mark_write_committed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteCompletion {
    Committed(InputAck),
    /// Fewer bytes than admitted were written: the epoch is now ambiguous.
    Ambiguous(InputReset),
}

/// A write lifecycle call that does not match the stream's state: a writer bug, never client input.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InputLifecycleError {
    #[error("INPUT_STREAM_UNKNOWN")]
    UnknownStream,
    #[error("INPUT_EPOCH_AMBIGUOUS")]
    Ambiguous,
    #[error("INPUT_WRITE_OUT_OF_ORDER: expected {expected:?}, got {got}")]
    OutOfOrder { expected: Option<u64>, got: u64 },
}

/// The host's sequenced-input state for every live stream. The owner serializes access (one mutex
/// per daemon) so admission and write completion for a pane never interleave.
#[derive(Debug, Default)]
pub struct InputAckAuthority {
    streams: HashMap<InputStreamKey, InputStreamState>,
    /// Highest epoch seen per `(client_instance_id, backend_session_id)`.
    epoch_floor: HashMap<(String, String), u64>,
}

impl InputAckAuthority {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stream(&self, key: &InputStreamKey) -> Option<&InputStreamState> {
        self.streams.get(key)
    }

    /// Validates one sequenced frame. `payload_sha256` is the lowercase hex digest the client
    /// sent; `live_pty_incarnation` is the incarnation of the PTY the write would reach.
    pub fn admit(
        &mut self,
        key: &InputStreamKey,
        seq: u64,
        payload: &[u8],
        payload_sha256: &str,
        live_pty_incarnation: &str,
    ) -> InputDecision {
        let digest = sha256(payload);
        if decode_digest(payload_sha256) != Some(digest) {
            return InputDecision::Reject(InputRejectReason::InvalidDigest);
        }
        if key.pty_incarnation != live_pty_incarnation {
            return InputDecision::Reset(InputReset {
                pty_incarnation: live_pty_incarnation.to_owned(),
                next_epoch: self.next_epoch(key),
                reason: InputResetReason::IncarnationChanged,
            });
        }
        if seq == 0 {
            return InputDecision::Reject(InputRejectReason::InvalidSequence);
        }
        let floor = self.epoch_floor.get(&key.client_session()).copied();
        if floor.is_some_and(|floor| key.input_epoch < floor) {
            return self.reset(key, InputResetReason::StaleEpoch);
        }
        if !self.streams.contains_key(key) {
            if seq != 1 {
                // Nothing proves what happened to sequences before `seq` (the record was lost
                // with a crashed daemon or never existed), so none of them may be fabricated.
                return self.reset(key, InputResetReason::WriteOutcomeUnknown);
            }
            self.open_stream(key);
        }
        let state = self.streams.get_mut(key).expect("stream opened above");
        if state.ambiguous {
            let reset = InputReset {
                pty_incarnation: key.pty_incarnation.clone(),
                next_epoch: key.input_epoch + 1,
                reason: InputResetReason::WriteOutcomeUnknown,
            };
            return InputDecision::Reset(reset);
        }
        let (accepted_seq, committed_seq) = (state.accepted_seq, state.committed_seq);
        if seq <= accepted_seq {
            let Some(stored) = state.digest_of(seq) else {
                let reset = InputReset {
                    pty_incarnation: key.pty_incarnation.clone(),
                    next_epoch: key.input_epoch + 1,
                    reason: InputResetReason::SequenceOutsideDedupWindow,
                };
                return InputDecision::Reset(reset);
            };
            if *stored != digest {
                return InputDecision::Reject(InputRejectReason::InputSeqDigestMismatch);
            }
            return if seq <= committed_seq {
                InputDecision::DuplicateAlreadyCommitted {
                    accepted_seq,
                    committed_seq,
                }
            } else {
                InputDecision::DuplicateInFlight {
                    accepted_seq,
                    committed_seq,
                }
            };
        }
        if state.refused {
            return InputDecision::Reset(InputReset {
                pty_incarnation: key.pty_incarnation.clone(),
                next_epoch: key.input_epoch + 1,
                reason: InputResetReason::InputRefused,
            });
        }
        if seq != accepted_seq + 1 {
            return InputDecision::Reject(InputRejectReason::OutOfOrderGap {
                expected: accepted_seq + 1,
            });
        }
        if payload.len() > MAX_INFLIGHT_INPUT_BYTES {
            return InputDecision::Reject(InputRejectReason::PayloadTooLarge {
                max: MAX_INFLIGHT_INPUT_BYTES,
            });
        }
        if state.pending_frames >= MAX_INFLIGHT_INPUT_FRAMES
            || state.pending_bytes + payload.len() > MAX_INFLIGHT_INPUT_BYTES
        {
            return InputDecision::Backpressure {
                accepted_seq,
                committed_seq,
            };
        }
        state.accepted_seq = seq;
        state.digest_ring.push_back((seq, digest));
        while state.digest_ring.len() > MAX_DEDUP_RING_LEN {
            state.digest_ring.pop_front();
        }
        state.queued.push_back((seq, payload.len()));
        state.pending_bytes += payload.len();
        state.pending_frames += 1;
        InputDecision::Admit { ack: state.ack() }
    }

    /// Whether `seq` was already admitted, so a replay of it writes nothing.
    pub fn has_accepted(&self, key: &InputStreamKey, seq: u64) -> bool {
        self.streams
            .get(key)
            .is_some_and(|state| seq <= state.accepted_seq)
    }

    /// Records that the input fence refused a frame of `key`'s epoch.
    pub fn refuse(&mut self, key: &InputStreamKey) {
        let floor = self.epoch_floor.get(&key.client_session()).copied();
        if floor.is_some_and(|floor| key.input_epoch < floor) {
            return;
        }
        if !self.streams.contains_key(key) {
            self.open_stream(key);
        }
        if let Some(state) = self.streams.get_mut(key) {
            state.refused = true;
        }
    }

    /// The writer is about to hand `seq` to the PTY. Refused for an ambiguous epoch, where the
    /// writer drops the frame instead.
    pub fn mark_write_started(
        &mut self,
        key: &InputStreamKey,
        seq: u64,
    ) -> Result<(), InputLifecycleError> {
        let state = self
            .streams
            .get_mut(key)
            .ok_or(InputLifecycleError::UnknownStream)?;
        if state.ambiguous {
            return Err(InputLifecycleError::Ambiguous);
        }
        let next = state.queued.front().map(|(queued, _)| *queued);
        if state.write_in_flight_seq.is_some() || next != Some(seq) {
            return Err(InputLifecycleError::OutOfOrder {
                expected: next,
                got: seq,
            });
        }
        state.write_in_flight_seq = Some(seq);
        Ok(())
    }

    /// The PTY write of `seq` returned having written `byte_len` bytes. Only a write of every
    /// admitted byte commits; anything less makes the epoch ambiguous.
    pub fn mark_write_committed(
        &mut self,
        key: &InputStreamKey,
        seq: u64,
        byte_len: usize,
    ) -> Result<WriteCompletion, InputLifecycleError> {
        let state = self
            .streams
            .get_mut(key)
            .ok_or(InputLifecycleError::UnknownStream)?;
        if state.ambiguous {
            return Err(InputLifecycleError::Ambiguous);
        }
        if state.write_in_flight_seq != Some(seq) {
            return Err(InputLifecycleError::OutOfOrder {
                expected: state.write_in_flight_seq,
                got: seq,
            });
        }
        let (_, expected_len) = state
            .queued
            .front()
            .copied()
            .expect("an in-flight write is queued");
        if byte_len != expected_len {
            return self
                .mark_write_ambiguous(key, seq)
                .map(WriteCompletion::Ambiguous);
        }
        state.queued.pop_front();
        state.write_in_flight_seq = None;
        state.committed_seq = seq;
        state.pending_bytes -= expected_len;
        state.pending_frames -= 1;
        Ok(WriteCompletion::Committed(state.ack()))
    }

    /// The PTY write of `seq` failed or timed out with an unknown number of bytes written. Every
    /// queued frame of the epoch is dropped and the client is reset to the next epoch.
    pub fn mark_write_ambiguous(
        &mut self,
        key: &InputStreamKey,
        seq: u64,
    ) -> Result<InputReset, InputLifecycleError> {
        let state = self
            .streams
            .get_mut(key)
            .ok_or(InputLifecycleError::UnknownStream)?;
        if !state.ambiguous && state.write_in_flight_seq != Some(seq) {
            return Err(InputLifecycleError::OutOfOrder {
                expected: state.write_in_flight_seq,
                got: seq,
            });
        }
        state.ambiguous = true;
        state.write_in_flight_seq = None;
        state.drop_pending();
        Ok(InputReset {
            pty_incarnation: key.pty_incarnation.clone(),
            next_epoch: key.input_epoch + 1,
            reason: InputResetReason::WriteOutcomeUnknown,
        })
    }

    /// Forgets every stream of a PTY session that ended.
    pub fn retire_session(&mut self, backend_session_id: &str) {
        self.streams
            .retain(|key, _| key.backend_session_id != backend_session_id);
        self.epoch_floor
            .retain(|(_, session), _| session != backend_session_id);
    }

    /// Writes every stream into `CompanionStateStore.input_dedup`, replacing the rows this module
    /// wrote before. Call on handover quiesce after the writers drained, through `run_blocking`.
    /// Returns the number of streams written.
    pub fn export_handover_snapshots(
        &self,
        store: &CompanionStateStore,
        now_ms: u64,
    ) -> Result<usize, CompanionStateError> {
        let rows: Vec<(String, InputDedupSnapshot)> = self
            .streams
            .iter()
            .map(|(key, state)| (key.snapshot_key(), encode_snapshot(key, state)))
            .collect();
        let count = rows.len();
        store.update(now_ms, move |companion| {
            companion
                .input_dedup
                .retain(|key, _| !key.starts_with(SNAPSHOT_KEY_PREFIX));
            companion.input_dedup.extend(rows);
            Ok(())
        })?;
        Ok(count)
    }

    /// Takes the rows a predecessor exported, keeping those whose session is live on the same
    /// incarnation (`live_incarnations`: backend session id to incarnation). The rows are removed
    /// from the store in the same transaction, so a later crash cannot replay a stale fence.
    ///
    /// A row with a write still in flight (the predecessor crashed mid-write) loads ambiguous, and
    /// sequences admitted but never started are released so the client can resend them. Call
    /// through `run_blocking`. Returns the number of streams loaded.
    pub fn import_handover_snapshots(
        &mut self,
        store: &CompanionStateStore,
        now_ms: u64,
        live_incarnations: &HashMap<String, String>,
    ) -> Result<usize, CompanionStateError> {
        let rows = store.update(now_ms, |companion| {
            let mut taken = BTreeMap::new();
            companion.input_dedup.retain(|key, row| {
                if !key.starts_with(SNAPSHOT_KEY_PREFIX) {
                    return true;
                }
                taken.insert(key.clone(), row.clone());
                false
            });
            Ok(taken)
        })?;
        let mut loaded = 0;
        for (row_key, row) in rows {
            let Some(key) = InputStreamKey::from_snapshot_key(&row_key) else {
                tracing::warn!("dropping unreadable input dedup snapshot key");
                continue;
            };
            if live_incarnations.get(&key.backend_session_id) != Some(&key.pty_incarnation) {
                continue;
            }
            let Some(state) = decode_snapshot(&row) else {
                tracing::warn!("dropping unreadable input dedup snapshot row");
                continue;
            };
            let floor = self
                .epoch_floor
                .entry(key.client_session())
                .or_insert(key.input_epoch);
            *floor = (*floor).max(key.input_epoch);
            self.streams.insert(key, state);
            loaded += 1;
        }
        Ok(loaded)
    }

    fn open_stream(&mut self, key: &InputStreamKey) {
        let client_session = key.client_session();
        // A new epoch supersedes every other epoch of this client on this session.
        self.streams
            .retain(|other, _| other.client_session() != client_session);
        self.epoch_floor.insert(client_session, key.input_epoch);
        self.streams
            .insert(key.clone(), InputStreamState::default());
    }

    fn next_epoch(&self, key: &InputStreamKey) -> u64 {
        let floor = self
            .epoch_floor
            .get(&key.client_session())
            .copied()
            .unwrap_or(0);
        key.input_epoch.max(floor) + 1
    }

    fn reset(&self, key: &InputStreamKey, reason: InputResetReason) -> InputDecision {
        InputDecision::Reset(InputReset {
            pty_incarnation: key.pty_incarnation.clone(),
            next_epoch: self.next_epoch(key),
            reason,
        })
    }
}

impl InputDecision {
    /// The control frame answering this decision, or `None` for a rejection (answered as an error).
    pub fn to_server_control(&self, key: &InputStreamKey) -> Option<ServerControlMessage> {
        match self {
            Self::Admit { ack } => Some(to_server_control_ack(key, *ack)),
            Self::DuplicateAlreadyCommitted {
                accepted_seq,
                committed_seq,
            }
            | Self::DuplicateInFlight {
                accepted_seq,
                committed_seq,
            }
            | Self::Backpressure {
                accepted_seq,
                committed_seq,
            } => Some(to_server_control_ack(
                key,
                InputAck {
                    accepted_seq: *accepted_seq,
                    committed_seq: *committed_seq,
                },
            )),
            Self::Reject(_) => None,
            Self::Reset(reset) => Some(to_server_control_reset(reset)),
        }
    }
}

pub fn to_server_control_ack(key: &InputStreamKey, ack: InputAck) -> ServerControlMessage {
    ServerControlMessage::InputAck {
        client_instance_id: key.client_instance_id.clone(),
        pty_incarnation: key.pty_incarnation.clone(),
        input_epoch: key.input_epoch,
        accepted_seq: ack.accepted_seq,
        committed_seq: ack.committed_seq,
    }
}

pub fn to_server_control_reset(reset: &InputReset) -> ServerControlMessage {
    ServerControlMessage::InputReset {
        pty_incarnation: reset.pty_incarnation.clone(),
        next_epoch: reset.next_epoch,
        reason: reset.reason.as_str().to_owned(),
    }
}

/// How a `RemoteWrite` is handled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteWriteRoute<'a> {
    /// No `input_seq`: an older client. Use the existing generation-fenced write path unchanged.
    Legacy { generation: &'a str, data: &'a str },
    /// A sequenced write: still fenced by `generation`, deduplicated by `key` and `seq`.
    Sequenced {
        generation: &'a str,
        data: &'a str,
        key: InputStreamKey,
        seq: u64,
        payload_sha256: &'a str,
    },
}

/// Classifies a `RemoteWrite` for the PTY `backend_session_id`; `None` for any other message.
pub fn route_remote_write<'a>(
    message: &'a ClientControlMessage,
    backend_session_id: &str,
) -> Option<Result<RemoteWriteRoute<'a>, InputRejectReason>> {
    let ClientControlMessage::RemoteWrite {
        generation,
        data,
        client_instance_id,
        pty_incarnation,
        input_epoch,
        input_seq,
        payload_sha256,
    } = message
    else {
        return None;
    };
    let Some(seq) = *input_seq else {
        return Some(Ok(RemoteWriteRoute::Legacy { generation, data }));
    };
    let (Some(client_instance_id), Some(pty_incarnation), Some(input_epoch), Some(payload_sha256)) = (
        client_instance_id,
        pty_incarnation,
        input_epoch,
        payload_sha256,
    ) else {
        return Some(Err(InputRejectReason::MissingInputIdentity));
    };
    Some(Ok(RemoteWriteRoute::Sequenced {
        generation,
        data,
        key: InputStreamKey {
            client_instance_id: client_instance_id.clone(),
            backend_session_id: backend_session_id.to_owned(),
            pty_incarnation: pty_incarnation.clone(),
            input_epoch: *input_epoch,
        },
        seq,
        payload_sha256,
    }))
}

fn sha256(payload: &[u8]) -> [u8; 32] {
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&Sha256::digest(payload));
    digest
}

fn encode_hex(digest: &[u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn decode_digest(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut digest = [0u8; 32];
    for (slot, pair) in digest.iter_mut().zip(bytes.chunks_exact(2)) {
        let high = char::from(pair[0]).to_digit(16)?;
        let low = char::from(pair[1]).to_digit(16)?;
        *slot = u8::try_from(high * 16 + low).ok()?;
    }
    Some(digest)
}

fn encode_snapshot(key: &InputStreamKey, state: &InputStreamState) -> InputDedupSnapshot {
    let mut fields = BTreeMap::new();
    fields.insert(FIELD_ACCEPTED.to_owned(), state.accepted_seq);
    fields.insert(FIELD_COMMITTED.to_owned(), state.committed_seq);
    fields.insert(FIELD_AMBIGUOUS.to_owned(), u64::from(state.ambiguous));
    if let Some(seq) = state.write_in_flight_seq {
        fields.insert(FIELD_WRITE_IN_FLIGHT.to_owned(), seq);
    }
    for (seq, digest) in &state.digest_ring {
        fields.insert(
            format!("{DIGEST_FIELD_PREFIX}{seq}:{}", encode_hex(digest)),
            *seq,
        );
    }
    InputDedupSnapshot {
        session_id: key.backend_session_id.clone(),
        request_ids: fields,
        active: !state.ambiguous,
        revision: state.committed_seq,
    }
}

/// Rebuilds a stream from an exported row. Queued frames never survive: those not started are
/// released (accepted rolls back to committed), and an in-flight one makes the epoch ambiguous.
fn decode_snapshot(row: &InputDedupSnapshot) -> Option<InputStreamState> {
    let fields = &row.request_ids;
    let accepted_seq = *fields.get(FIELD_ACCEPTED)?;
    let committed_seq = *fields.get(FIELD_COMMITTED)?;
    if committed_seq > accepted_seq {
        return None;
    }
    let mut ring = Vec::new();
    for (name, value) in fields.range(DIGEST_FIELD_PREFIX.to_owned()..) {
        let Some(rest) = name.strip_prefix(DIGEST_FIELD_PREFIX) else {
            break;
        };
        let (seq, hex) = rest.split_once(':')?;
        let seq: u64 = seq.parse().ok()?;
        if seq != *value {
            return None;
        }
        ring.push((seq, decode_digest(hex)?));
    }
    // Field names sort as strings, so order the ring numerically and require it contiguous.
    ring.sort_unstable_by_key(|(seq, _)| *seq);
    if ring.windows(2).any(|pair| pair[1].0 != pair[0].0 + 1)
        || ring.last().is_some_and(|(last, _)| *last != accepted_seq)
        || ring.len() > MAX_DEDUP_RING_LEN
    {
        return None;
    }
    let crashed_mid_write = fields.contains_key(FIELD_WRITE_IN_FLIGHT);
    let ambiguous = crashed_mid_write || fields.get(FIELD_AMBIGUOUS).is_some_and(|flag| *flag != 0);
    let (accepted_seq, digest_ring): (u64, VecDeque<(u64, [u8; 32])>) = if ambiguous {
        (accepted_seq, ring.into())
    } else {
        ring.retain(|(seq, _)| *seq <= committed_seq);
        (committed_seq, ring.into())
    };
    Some(InputStreamState {
        accepted_seq,
        committed_seq,
        pending_bytes: 0,
        pending_frames: 0,
        digest_ring,
        write_in_flight_seq: None,
        ambiguous,
        refused: false,
        queued: VecDeque::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const INCARNATION: &str = "inc-1";

    fn key(epoch: u64) -> InputStreamKey {
        InputStreamKey {
            client_instance_id: "c-1".into(),
            backend_session_id: "pty-1".into(),
            pty_incarnation: INCARNATION.into(),
            input_epoch: epoch,
        }
    }

    fn hex(payload: &[u8]) -> String {
        encode_hex(&sha256(payload))
    }

    /// A pane writer that counts the bytes it hands to the PTY.
    #[derive(Default)]
    struct FakePty {
        writes: Vec<Vec<u8>>,
    }

    impl FakePty {
        /// Admits `payload` and, when admitted, writes it in full.
        fn send(
            &mut self,
            authority: &mut InputAckAuthority,
            key: &InputStreamKey,
            seq: u64,
            payload: &[u8],
        ) -> InputDecision {
            let decision = authority.admit(key, seq, payload, &hex(payload), INCARNATION);
            if matches!(decision, InputDecision::Admit { .. }) {
                authority.mark_write_started(key, seq).unwrap();
                self.writes.push(payload.to_vec());
                assert_eq!(
                    authority
                        .mark_write_committed(key, seq, payload.len())
                        .unwrap(),
                    WriteCompletion::Committed(InputAck {
                        accepted_seq: seq,
                        committed_seq: seq
                    })
                );
            }
            decision
        }
    }

    fn store() -> (tempfile::TempDir, CompanionStateStore) {
        let dir = tempfile::tempdir().unwrap();
        let store =
            CompanionStateStore::open(dir.path().join("team-machine-state.v1.json")).unwrap();
        (dir, store)
    }

    fn live() -> HashMap<String, String> {
        HashMap::from([("pty-1".to_owned(), INCARNATION.to_owned())])
    }

    #[test]
    fn committed_follows_accepted_only_after_the_full_write() {
        let mut authority = InputAckAuthority::new();
        let key = key(1);
        for seq in 1..=3u64 {
            let payload = format!("k{seq}");
            assert_eq!(
                authority.admit(
                    &key,
                    seq,
                    payload.as_bytes(),
                    &hex(payload.as_bytes()),
                    INCARNATION
                ),
                InputDecision::Admit {
                    ack: InputAck {
                        accepted_seq: seq,
                        committed_seq: 0
                    }
                }
            );
        }
        let state = authority.stream(&key).unwrap();
        assert_eq!((state.pending_frames, state.pending_bytes), (3, 6));

        authority.mark_write_started(&key, 1).unwrap();
        assert_eq!(
            authority.stream(&key).unwrap().committed_seq,
            0,
            "a started write commits nothing"
        );
        assert_eq!(
            authority.mark_write_committed(&key, 1, 2).unwrap(),
            WriteCompletion::Committed(InputAck {
                accepted_seq: 3,
                committed_seq: 1
            })
        );
        assert_eq!(
            authority.mark_write_started(&key, 3),
            Err(InputLifecycleError::OutOfOrder {
                expected: Some(2),
                got: 3
            })
        );
        let state = authority.stream(&key).unwrap();
        assert_eq!((state.pending_frames, state.pending_bytes), (2, 4));
    }

    #[test]
    fn dropped_ack_replay_over_a_new_generation_writes_once() {
        let mut authority = InputAckAuthority::new();
        let mut pty = FakePty::default();
        let frame = |generation: &str| ClientControlMessage::RemoteWrite {
            generation: generation.into(),
            data: "ls\r".into(),
            client_instance_id: Some("c-1".into()),
            pty_incarnation: Some(INCARNATION.into()),
            input_epoch: Some(1),
            input_seq: Some(1),
            payload_sha256: Some(hex(b"ls\r")),
        };
        let mut decisions = Vec::new();
        // The ACK of the first socket is lost; the client replays on a new socket generation.
        for generation in ["7", "8"] {
            let message = frame(generation);
            let Some(Ok(RemoteWriteRoute::Sequenced {
                key,
                seq,
                data,
                payload_sha256,
                ..
            })) = route_remote_write(&message, "pty-1")
            else {
                panic!("expected a sequenced write");
            };
            assert_eq!(payload_sha256, hex(b"ls\r"));
            decisions.push(pty.send(&mut authority, &key, seq, data.as_bytes()));
        }
        assert!(matches!(decisions[0], InputDecision::Admit { .. }));
        assert_eq!(
            decisions[1],
            InputDecision::DuplicateAlreadyCommitted {
                accepted_seq: 1,
                committed_seq: 1
            }
        );
        assert_eq!(pty.writes.len(), 1);
        assert_eq!(
            serde_json::to_value(decisions[1].to_server_control(&key(1)).unwrap()).unwrap(),
            serde_json::json!({
                "type": "inputAck",
                "clientInstanceId": "c-1",
                "ptyIncarnation": INCARNATION,
                "inputEpoch": 1,
                "acceptedSeq": 1,
                "committedSeq": 1,
            })
        );
    }

    #[test]
    fn replay_of_a_queued_frame_is_not_queued_twice() {
        let mut authority = InputAckAuthority::new();
        let key = key(1);
        assert!(matches!(
            authority.admit(&key, 1, b"a", &hex(b"a"), INCARNATION),
            InputDecision::Admit { .. }
        ));
        assert_eq!(
            authority.admit(&key, 1, b"a", &hex(b"a"), INCARNATION),
            InputDecision::DuplicateInFlight {
                accepted_seq: 1,
                committed_seq: 0
            }
        );
        assert_eq!(
            authority.admit(&key, 1, b"b", &hex(b"b"), INCARNATION),
            InputDecision::Reject(InputRejectReason::InputSeqDigestMismatch)
        );
        assert_eq!(authority.stream(&key).unwrap().pending_frames, 1);
    }

    #[test]
    fn reused_committed_seq_with_other_bytes_is_rejected() {
        let mut authority = InputAckAuthority::new();
        let mut pty = FakePty::default();
        let key = key(1);
        pty.send(&mut authority, &key, 1, b"rm -i x\r");
        assert_eq!(
            pty.send(&mut authority, &key, 1, b"rm -f x\r"),
            InputDecision::Reject(InputRejectReason::InputSeqDigestMismatch)
        );
        assert_eq!(pty.writes.len(), 1);
    }

    #[test]
    fn a_digest_that_does_not_match_the_payload_is_rejected() {
        let mut authority = InputAckAuthority::new();
        let key = key(1);
        for digest in [hex(b"other"), "zz".repeat(32), "ab".into()] {
            assert_eq!(
                authority.admit(&key, 1, b"a", &digest, INCARNATION),
                InputDecision::Reject(InputRejectReason::InvalidDigest)
            );
        }
        assert!(
            authority.stream(&key).is_none(),
            "a rejected frame opens no stream"
        );
        let upper = hex(b"a").to_uppercase();
        assert!(matches!(
            authority.admit(&key, 1, b"a", &upper, INCARNATION),
            InputDecision::Admit { .. }
        ));
    }

    #[test]
    fn a_sequence_gap_is_rejected_with_the_expected_sequence() {
        let mut authority = InputAckAuthority::new();
        let mut pty = FakePty::default();
        let key = key(1);
        pty.send(&mut authority, &key, 1, b"a");
        assert_eq!(
            pty.send(&mut authority, &key, 3, b"c"),
            InputDecision::Reject(InputRejectReason::OutOfOrderGap { expected: 2 })
        );
        assert_eq!(
            pty.send(&mut authority, &key, 0, b"z"),
            InputDecision::Reject(InputRejectReason::InvalidSequence)
        );
    }

    #[test]
    fn partial_write_resets_the_epoch_as_write_outcome_unknown() {
        let mut authority = InputAckAuthority::new();
        let key = key(4);
        authority.admit(&key, 1, b"abc", &hex(b"abc"), INCARNATION);
        authority.admit(&key, 2, b"def", &hex(b"def"), INCARNATION);
        authority.mark_write_started(&key, 1).unwrap();
        let expected = InputReset {
            pty_incarnation: INCARNATION.into(),
            next_epoch: 5,
            reason: InputResetReason::WriteOutcomeUnknown,
        };
        assert_eq!(
            authority.mark_write_committed(&key, 1, 2).unwrap(),
            WriteCompletion::Ambiguous(expected.clone())
        );
        let state = authority.stream(&key).unwrap();
        assert_eq!(state.committed_seq, 0, "a partial write never commits");
        assert!(state.ambiguous);
        assert_eq!((state.pending_frames, state.pending_bytes), (0, 0));
        assert_eq!(
            authority.mark_write_started(&key, 2),
            Err(InputLifecycleError::Ambiguous)
        );
        // Every later frame of the epoch, a replay included, answers with the same reset.
        for (seq, payload) in [(1, b"abc"), (3, b"ghi")] {
            assert_eq!(
                authority.admit(&key, seq, payload, &hex(payload), INCARNATION),
                InputDecision::Reset(expected.clone())
            );
        }
        assert_eq!(
            serde_json::to_value(to_server_control_reset(&expected)).unwrap(),
            serde_json::json!({
                "type": "inputReset",
                "ptyIncarnation": INCARNATION,
                "nextEpoch": 5,
                "reason": "writeOutcomeUnknown",
            })
        );
        // The client continues on the next epoch from sequence 1.
        let mut pty = FakePty::default();
        assert!(matches!(
            pty.send(&mut authority, &self::key(5), 1, b"x"),
            InputDecision::Admit { .. }
        ));
        assert!(
            authority.stream(&key).is_none(),
            "the new epoch supersedes the ambiguous one"
        );
    }

    #[test]
    fn io_error_or_timeout_resets_the_epoch() {
        let mut authority = InputAckAuthority::new();
        let key = key(1);
        authority.admit(&key, 1, b"a", &hex(b"a"), INCARNATION);
        authority.mark_write_started(&key, 1).unwrap();
        let reset = authority.mark_write_ambiguous(&key, 1).unwrap();
        assert_eq!(reset.reason, InputResetReason::WriteOutcomeUnknown);
        assert_eq!(reset.next_epoch, 2);
        assert_eq!(authority.stream(&key).unwrap().committed_seq, 0);
    }

    #[test]
    fn a_new_pty_incarnation_resets_the_client() {
        let mut authority = InputAckAuthority::new();
        let key = key(2);
        assert_eq!(
            authority.admit(&key, 1, b"a", &hex(b"a"), "inc-2"),
            InputDecision::Reset(InputReset {
                pty_incarnation: "inc-2".into(),
                next_epoch: 3,
                reason: InputResetReason::IncarnationChanged,
            })
        );
    }

    #[test]
    fn backpressure_at_256_kib_in_flight() {
        let mut authority = InputAckAuthority::new();
        let key = key(1);
        let payload = vec![b'x'; 1024];
        let digest = hex(&payload);
        for seq in 1..=256u64 {
            assert!(matches!(
                authority.admit(&key, seq, &payload, &digest, INCARNATION),
                InputDecision::Admit { .. }
            ));
        }
        assert_eq!(
            authority.stream(&key).unwrap().pending_bytes,
            MAX_INFLIGHT_INPUT_BYTES
        );
        assert_eq!(
            authority.admit(&key, 257, b"y", &hex(b"y"), INCARNATION),
            InputDecision::Backpressure {
                accepted_seq: 256,
                committed_seq: 0
            }
        );
        // Backpressure keeps the state; a completed write frees room for the same sequence.
        authority.mark_write_started(&key, 1).unwrap();
        authority
            .mark_write_committed(&key, 1, payload.len())
            .unwrap();
        assert!(matches!(
            authority.admit(&key, 257, b"y", &hex(b"y"), INCARNATION),
            InputDecision::Admit { .. }
        ));
        let huge = vec![b'z'; MAX_INFLIGHT_INPUT_BYTES + 1];
        assert_eq!(
            authority.admit(&key, 258, &huge, &hex(&huge), INCARNATION),
            InputDecision::Reject(InputRejectReason::PayloadTooLarge {
                max: MAX_INFLIGHT_INPUT_BYTES
            })
        );
    }

    #[test]
    fn backpressure_at_frame_1025() {
        let mut authority = InputAckAuthority::new();
        let key = key(1);
        let digest = hex(b"k");
        for seq in 1..=MAX_INFLIGHT_INPUT_FRAMES as u64 {
            assert!(matches!(
                authority.admit(&key, seq, b"k", &digest, INCARNATION),
                InputDecision::Admit { .. }
            ));
        }
        assert_eq!(
            authority.admit(&key, 1025, b"k", &digest, INCARNATION),
            InputDecision::Backpressure {
                accepted_seq: 1024,
                committed_seq: 0
            }
        );
        assert_eq!(authority.stream(&key).unwrap().accepted_seq, 1024);
    }

    #[test]
    fn a_replay_older_than_the_dedup_ring_resets() {
        let mut authority = InputAckAuthority::new();
        let mut pty = FakePty::default();
        let key = key(1);
        let total = MAX_DEDUP_RING_LEN as u64 + 10;
        for seq in 1..=total {
            pty.send(&mut authority, &key, seq, b"k");
        }
        assert_eq!(
            authority.stream(&key).unwrap().digest_ring.len(),
            MAX_DEDUP_RING_LEN
        );
        assert_eq!(
            pty.send(&mut authority, &key, 10, b"k"),
            InputDecision::Reset(InputReset {
                pty_incarnation: INCARNATION.into(),
                next_epoch: 2,
                reason: InputResetReason::SequenceOutsideDedupWindow,
            })
        );
        assert_eq!(
            pty.send(&mut authority, &key, 11, b"k"),
            InputDecision::DuplicateAlreadyCommitted {
                accepted_seq: total,
                committed_seq: total
            }
        );
        assert_eq!(pty.writes.len() as u64, total);
    }

    #[test]
    fn a_superseded_epoch_is_reset_as_stale() {
        let mut authority = InputAckAuthority::new();
        let mut pty = FakePty::default();
        pty.send(&mut authority, &key(3), 1, b"a");
        assert_eq!(
            pty.send(&mut authority, &key(2), 1, b"a"),
            InputDecision::Reset(InputReset {
                pty_incarnation: INCARNATION.into(),
                next_epoch: 4,
                reason: InputResetReason::StaleEpoch,
            })
        );
        assert_eq!(pty.writes.len(), 1);
    }

    #[test]
    fn graceful_handover_preserves_dedup_and_writes_once() {
        let (_dir, store) = store();
        store
            .update(0, |state| {
                state.input_dedup.insert(
                    "other".into(),
                    InputDedupSnapshot {
                        active: true,
                        ..Default::default()
                    },
                );
                Ok(())
            })
            .unwrap();
        let mut old = InputAckAuthority::new();
        let mut pty = FakePty::default();
        let key = key(1);
        pty.send(&mut old, &key, 1, b"echo 1\r");
        pty.send(&mut old, &key, 2, b"echo 2\r");
        assert_eq!(old.export_handover_snapshots(&store, 0).unwrap(), 1);

        let mut adopted = InputAckAuthority::new();
        assert_eq!(
            adopted
                .import_handover_snapshots(&store, 0, &live())
                .unwrap(),
            1
        );
        assert_eq!(
            adopted.stream(&key),
            old.stream(&key),
            "committed_seq and digest ring verbatim"
        );
        // The client never saw the ACK for seq 2 and replays it to the adopting daemon.
        assert_eq!(
            pty.send(&mut adopted, &key, 2, b"echo 2\r"),
            InputDecision::DuplicateAlreadyCommitted {
                accepted_seq: 2,
                committed_seq: 2
            }
        );
        assert_eq!(
            pty.send(&mut adopted, &key, 2, b"echo X\r"),
            InputDecision::Reject(InputRejectReason::InputSeqDigestMismatch)
        );
        assert!(matches!(
            pty.send(&mut adopted, &key, 3, b"echo 3\r"),
            InputDecision::Admit { .. }
        ));
        assert_eq!(
            pty.writes.len(),
            3,
            "seq 2 reached the PTY exactly once across the handover"
        );

        // Import consumed this module's rows and left every other row alone.
        let state = store.snapshot().unwrap();
        assert_eq!(state.input_dedup.keys().collect::<Vec<_>>(), ["other"]);
    }

    #[test]
    fn handover_releases_frames_that_were_queued_but_never_written() {
        let (_dir, store) = store();
        let mut old = InputAckAuthority::new();
        let mut pty = FakePty::default();
        let key = key(1);
        pty.send(&mut old, &key, 1, b"a");
        old.admit(&key, 2, b"b", &hex(b"b"), INCARNATION);
        old.export_handover_snapshots(&store, 0).unwrap();

        let mut adopted = InputAckAuthority::new();
        adopted
            .import_handover_snapshots(&store, 0, &live())
            .unwrap();
        let state = adopted.stream(&key).unwrap();
        assert_eq!(
            (state.accepted_seq, state.committed_seq, state.ambiguous),
            (1, 1, false)
        );
        assert!(matches!(
            pty.send(&mut adopted, &key, 2, b"b"),
            InputDecision::Admit { .. }
        ));
        assert_eq!(pty.writes, [b"a".to_vec(), b"b".to_vec()]);
    }

    #[test]
    fn crash_with_a_write_in_flight_loads_ambiguous() {
        let (_dir, store) = store();
        let mut old = InputAckAuthority::new();
        let mut pty = FakePty::default();
        let key = key(6);
        pty.send(&mut old, &key, 1, b"a");
        old.admit(&key, 2, b"b", &hex(b"b"), INCARNATION);
        old.mark_write_started(&key, 2).unwrap();
        // The daemon persisted its fence and died before the write of seq 2 reported back.
        old.export_handover_snapshots(&store, 0).unwrap();

        let mut adopted = InputAckAuthority::new();
        adopted
            .import_handover_snapshots(&store, 0, &live())
            .unwrap();
        let reset = InputDecision::Reset(InputReset {
            pty_incarnation: INCARNATION.into(),
            next_epoch: 7,
            reason: InputResetReason::WriteOutcomeUnknown,
        });
        assert_eq!(pty.send(&mut adopted, &key, 2, b"b"), reset);
        assert_eq!(
            pty.send(&mut adopted, &key, 1, b"a"),
            reset,
            "no proof of write is fabricated"
        );
        assert_eq!(pty.writes.len(), 1);
    }

    #[test]
    fn a_lost_record_or_new_incarnation_never_fabricates_a_fence() {
        let (_dir, store) = store();
        let mut old = InputAckAuthority::new();
        let mut pty = FakePty::default();
        let key = key(1);
        pty.send(&mut old, &key, 1, b"a");
        old.export_handover_snapshots(&store, 0).unwrap();

        let mut adopted = InputAckAuthority::new();
        let respawned = HashMap::from([("pty-1".to_owned(), "inc-2".to_owned())]);
        assert_eq!(
            adopted
                .import_handover_snapshots(&store, 0, &respawned)
                .unwrap(),
            0
        );
        assert!(adopted.stream(&key).is_none());
        // With no record, a mid-stream sequence cannot be proven written or unwritten.
        let decision = pty.send(&mut adopted, &key, 2, b"b");
        assert!(matches!(
            decision,
            InputDecision::Reset(InputReset {
                reason: InputResetReason::WriteOutcomeUnknown,
                next_epoch: 2,
                ..
            })
        ));
        assert_eq!(pty.writes.len(), 1);
    }

    #[test]
    fn snapshot_rows_round_trip_and_refuse_corruption() {
        let mut authority = InputAckAuthority::new();
        let mut pty = FakePty::default();
        let key = key(1);
        for seq in 1..=12u64 {
            pty.send(&mut authority, &key, seq, format!("{seq}").as_bytes());
        }
        let state = authority.stream(&key).unwrap();
        let row = encode_snapshot(&key, state);
        assert_eq!(row.session_id, "pty-1");
        assert_eq!(
            decode_snapshot(&row).as_ref(),
            Some(state),
            "numeric ring order survives string sort"
        );
        assert_eq!(
            InputStreamKey::from_snapshot_key(&key.snapshot_key()),
            Some(key.clone())
        );

        let mut gap = row.clone();
        let first = gap
            .request_ids
            .keys()
            .find(|name| name.starts_with("digest:5:"))
            .unwrap()
            .clone();
        gap.request_ids.remove(&first);
        assert_eq!(decode_snapshot(&gap), None);
        let mut inverted = row;
        inverted.request_ids.insert(FIELD_COMMITTED.into(), 13);
        assert_eq!(decode_snapshot(&inverted), None);
    }

    #[test]
    fn legacy_remote_write_keeps_the_generation_fenced_path() {
        let legacy = ClientControlMessage::RemoteWrite {
            generation: "7".into(),
            data: "ls\r".into(),
            client_instance_id: None,
            pty_incarnation: None,
            input_epoch: None,
            input_seq: None,
            payload_sha256: None,
        };
        assert_eq!(
            route_remote_write(&legacy, "pty-1"),
            Some(Ok(RemoteWriteRoute::Legacy {
                generation: "7",
                data: "ls\r"
            }))
        );
        let partial = ClientControlMessage::RemoteWrite {
            generation: "7".into(),
            data: "ls\r".into(),
            client_instance_id: Some("c-1".into()),
            pty_incarnation: None,
            input_epoch: Some(1),
            input_seq: Some(1),
            payload_sha256: Some(hex(b"ls\r")),
        };
        assert_eq!(
            route_remote_write(&partial, "pty-1"),
            Some(Err(InputRejectReason::MissingInputIdentity))
        );
        assert_eq!(
            route_remote_write(&ClientControlMessage::Ping, "pty-1"),
            None
        );
    }
}
