//! Sequenced and local input writes, resize and input acknowledgement authority.

use super::*;

/// The `remoteStatus` generation of a local PTY socket with sequenced input on. A local PTY has no
/// reconnect generation: the client echoes this value on `remoteWrite` / `remoteResize`, and the
/// PTY incarnation fences its input instead.
pub(super) const LOCAL_INPUT_GENERATION: &str = "0";

/// How long one sequenced PTY write may take before its outcome counts as unknown.
pub(super) const SEQUENCED_INPUT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// The incarnation of the local PTY behind `session_id`: the session backend's answer, else the
/// gateway's terminal service, which owns the PTYs the daemon's session router serves locally.
pub(super) fn live_pty_incarnation(state: &RemoteGatewayState, session_id: &str) -> Option<String> {
    state
        .session_backend
        .pty_incarnation(session_id)
        .or_else(|| {
            RemoteSessionBackend::pty_incarnation(state.terminal_service.as_ref(), session_id)
        })
}

/// On a socket with sequenced input on, a `remoteResize` at [`LOCAL_INPUT_GENERATION`] is the
/// client's plain resize of the local PTY.
pub(super) fn local_remote_resize(
    control: ClientControlMessage,
    input_ack: bool,
) -> ClientControlMessage {
    match control {
        ClientControlMessage::RemoteResize {
            generation,
            cols,
            rows,
        } if input_ack && generation == LOCAL_INPUT_GENERATION => {
            ClientControlMessage::Resize { cols, rows }
        }
        other => other,
    }
}

/// A sequenced write handed to the PTY. Dropped before it is settled (the socket closed mid-write),
/// it makes the epoch ambiguous, because whether the bytes reached the PTY is unknown.
pub(super) struct PendingSequencedWrite<'a> {
    pub(super) key: &'a crate::remote::input_ack::InputStreamKey,
    pub(super) seq: u64,
    pub(super) settled: bool,
}

impl PendingSequencedWrite<'_> {
    /// Records the write's outcome, `Some(bytes)` written or `None` when it failed or timed out,
    /// and returns the frame answering it.
    pub(super) fn settle(
        mut self,
        written: Option<usize>,
    ) -> Option<crate::remote::protocol::ServerControlMessage> {
        use crate::remote::input_ack::{
            to_server_control_ack, to_server_control_reset, WriteCompletion,
        };
        self.settled = true;
        let mut authority = input_ack_authority().lock();
        let answer = match written {
            Some(bytes) => authority
                .mark_write_committed(self.key, self.seq, bytes)
                .map(|completion| match completion {
                    WriteCompletion::Committed(ack) => to_server_control_ack(self.key, ack),
                    WriteCompletion::Ambiguous(reset) => to_server_control_reset(&reset),
                }),
            None => authority
                .mark_write_ambiguous(self.key, self.seq)
                .map(|reset| to_server_control_reset(&reset)),
        };
        answer
            .inspect_err(|error| tracing::warn!(%error, "sequenced input outcome was not recorded"))
            .ok()
    }
}

impl Drop for PendingSequencedWrite<'_> {
    fn drop(&mut self) {
        if !self.settled {
            let _ = input_ack_authority()
                .lock()
                .mark_write_ambiguous(self.key, self.seq);
        }
    }
}

/// Admits one sequenced frame against `live_incarnation` and starts its write. `Err` carries what
/// answers a frame that must not be written now: its `inputAck` / `inputReset` / `error`, or
/// nothing when the write could not start.
pub(super) fn admit_sequenced_write(
    key: &crate::remote::input_ack::InputStreamKey,
    seq: u64,
    data: &str,
    payload_sha256: &str,
    live_incarnation: &str,
) -> Result<(), Option<Message>> {
    use crate::remote::input_ack::InputDecision;
    let decision = {
        let mut authority = input_ack_authority().lock();
        let decision = authority.admit(key, seq, data.as_bytes(), payload_sha256, live_incarnation);
        if matches!(decision, InputDecision::Admit { .. }) {
            if let Err(error) = authority.mark_write_started(key, seq) {
                tracing::warn!(%error, "sequenced input write could not start");
                return Err(None);
            }
        }
        decision
    };
    match decision {
        InputDecision::Admit { .. } => Ok(()),
        InputDecision::Reject(reason) => Err(Some(input_error_message(reason.as_str()))),
        other => Err(other
            .to_server_control(key)
            .map(|control| server_control_message(&control))),
    }
}

/// Runs the write of an admitted sequenced frame of `len` bytes and returns its `inputAck`, or the
/// `inputReset` of an epoch made ambiguous by a failed, timed-out or abandoned write.
pub(super) async fn run_sequenced_write<E>(
    key: &crate::remote::input_ack::InputStreamKey,
    seq: u64,
    len: usize,
    write: impl std::future::Future<Output = Result<(), E>>,
) -> Option<Message> {
    let pending = PendingSequencedWrite {
        key,
        seq,
        settled: false,
    };
    let written = tokio::time::timeout(SEQUENCED_INPUT_WRITE_TIMEOUT, write).await;
    let written = matches!(written, Ok(Ok(()))).then_some(len);
    pending
        .settle(written)
        .map(|control| server_control_message(&control))
}

/// Writes one `remoteWrite` that arrived on an SSH terminal socket with sequenced input on and
/// returns the frame answering it.
///
/// A frame without `input_seq` takes the unchanged generation-fenced path ([`ssh_control`]) and is
/// answered with nothing. A sequenced frame is admitted by [`input_ack_authority`] against the
/// incarnation of the session's current recovery generation, written with the generation the client
/// chose (the runtime still fences it atomically), and committed or made ambiguous exactly like a
/// local PTY's.
pub(super) async fn ssh_remote_write(
    backend: &Arc<dyn RemoteSessionBackend>,
    session_id: &str,
    control: &ClientControlMessage,
    recovery_state: &parking_lot::RwLock<Option<RemoteRecoveryStatus>>,
) -> Option<Message> {
    use crate::remote::input_ack::RemoteWriteRoute;
    let (generation, data, key, seq, payload_sha256) =
        match crate::remote::input_ack::route_remote_write(control, session_id)? {
            Err(reason) => return Some(input_error_message(reason.as_str())),
            Ok(RemoteWriteRoute::Legacy { .. }) => {
                ssh_control(backend, session_id, control, true).await;
                return None;
            }
            Ok(RemoteWriteRoute::Sequenced {
                generation,
                data,
                key,
                seq,
                payload_sha256,
            }) => (generation, data, key, seq, payload_sha256),
        };
    let Ok(generation) = generation.parse::<u64>() else {
        return Some(input_error_message("STALE_GENERATION"));
    };
    let Some(live_generation) = recovery_state
        .read()
        .as_ref()
        .map(|status| status.generation)
    else {
        return Some(input_error_message("SESSION_NOT_FOUND"));
    };
    let live_incarnation = ssh_input_incarnation(live_generation);
    // A stream on an older incarnation is answered by admission with its `inputReset`; a frame on
    // the live incarnation must also carry the live generation, or it is refused unadmitted.
    if key.pty_incarnation == live_incarnation && generation != live_generation {
        return Some(input_error_message("STALE_GENERATION"));
    }
    if let Err(answer) = admit_sequenced_write(&key, seq, data, payload_sha256, &live_incarnation) {
        return answer;
    }
    run_sequenced_write(
        &key,
        seq,
        data.len(),
        backend.write_generation(session_id, generation, data.as_bytes()),
    )
    .await
}

/// Writes one `remoteWrite` that arrived on a local PTY socket with sequenced input on and returns
/// the frame answering it.
///
/// A frame without `input_seq` is written exactly as an older client's and answered with nothing.
/// A sequenced frame is admitted by [`input_ack_authority`] against the live PTY incarnation,
/// written, and committed (or, on a short write, an error or a timeout, made ambiguous); the answer
/// is its `inputAck` / `inputReset`, or an `error` naming why the frame was refused.
pub(super) async fn local_remote_write(
    state: &RemoteGatewayState,
    session_id: &str,
    control: &ClientControlMessage,
    remote: bool,
) -> Option<Message> {
    use crate::remote::input_ack::RemoteWriteRoute;
    let (data, sequenced) = match crate::remote::input_ack::route_remote_write(control, session_id)?
    {
        Err(reason) => return Some(input_error_message(reason.as_str())),
        Ok(RemoteWriteRoute::Legacy { generation, data }) => {
            if generation != LOCAL_INPUT_GENERATION {
                return None;
            }
            (data, None)
        }
        Ok(RemoteWriteRoute::Sequenced {
            generation,
            data,
            key,
            seq,
            payload_sha256,
        }) => {
            if generation != LOCAL_INPUT_GENERATION {
                return Some(input_error_message("STALE_GENERATION"));
            }
            let Some(live_incarnation) = live_pty_incarnation(state, session_id) else {
                return Some(input_error_message("SESSION_NOT_FOUND"));
            };
            if let Err(answer) =
                admit_sequenced_write(&key, seq, data, payload_sha256, &live_incarnation)
            {
                return answer;
            }
            (data, Some((key, seq)))
        }
    };
    agent_control_service::note_raw_write(&state.agent_events, session_id);
    agent_control_service::note_human_keystrokes_bytes(session_id, data.as_bytes());
    note_remote_input(state, remote, data.as_bytes());
    let answer = match &sequenced {
        None => {
            let _ = state
                .session_backend
                .write_input(session_id, data.as_bytes())
                .await;
            None
        }
        Some((key, seq)) => {
            run_sequenced_write(
                key,
                *seq,
                data.len(),
                state
                    .session_backend
                    .write_input(session_id, data.as_bytes()),
            )
            .await
        }
    };
    // A chat submit right behind these keys waits for the pane to read them.
    reference_chat_runtime()
        .input
        .note_raw_input(session_id, reference_input::SystemReferenceClock.now_ms());
    answer
}

pub(crate) fn terminal_outcome_message(
    session_id: &str,
    outcome: crate::remote::backend::RemotePairedRecoveryOutcome,
) -> Message {
    Message::Text(
        serde_json::json!({
            "type": "terminalOutcome",
            "target": {
                "sessionId": session_id,
                "backendSessionId": outcome.backend_session_id,
                "daemonEpoch": outcome.daemon_epoch,
            },
            "incarnation": outcome.incarnation,
            "generation": outcome.generation.map(|generation| generation.to_string()),
            "state": outcome.state,
            "blockedReason": outcome.blocked_reason,
            "exitCode": outcome.exit_code,
        })
        .to_string()
        .into(),
    )
}

/// The host's sequenced-input authority (`inputAckV1`), shared by every terminal socket of this
/// process and by the daemon's handover export and import.
pub(crate) fn input_ack_authority(
) -> &'static parking_lot::Mutex<crate::remote::input_ack::InputAckAuthority> {
    static AUTHORITY: std::sync::LazyLock<
        parking_lot::Mutex<crate::remote::input_ack::InputAckAuthority>,
    > = std::sync::LazyLock::new(Default::default);
    &AUTHORITY
}
