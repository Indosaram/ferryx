//! Sequenced and local input writes, resize and input acknowledgement authority.

use super::*;

/// The `remoteStatus` generation of a local PTY socket with sequenced input on. A local PTY has no
/// reconnect generation: the client echoes this value on `remoteWrite` / `remoteResize`, and the
/// PTY incarnation fences its input instead.
pub const LOCAL_INPUT_GENERATION: &str = "0";

/// How long one sequenced PTY write may take before its outcome counts as unknown.
pub const SEQUENCED_INPUT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// The incarnation of the local PTY behind `session_id`: the session backend's answer, else the
/// gateway's terminal service, which owns the PTYs the daemon's session router serves locally.
pub fn live_pty_incarnation(state: &RemoteGatewayState, session_id: &str) -> Option<String> {
    state
        .session_backend
        .pty_incarnation(session_id)
        .or_else(|| {
            RemoteSessionBackend::pty_incarnation(state.terminal_service.as_ref(), session_id)
        })
}

/// On a socket with sequenced input on, a `remoteResize` at [`LOCAL_INPUT_GENERATION`] is the
/// client's plain resize of the local PTY.
pub fn local_remote_resize(control: ClientControlMessage, input_ack: bool) -> ClientControlMessage {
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
pub struct PendingSequencedWrite<'a> {
    pub key: &'a crate::remote::input_ack::InputStreamKey,
    pub seq: u64,
    pub settled: bool,
}

impl PendingSequencedWrite<'_> {
    /// Records the write's outcome, `Some(bytes)` written or `None` when it failed or timed out,
    /// and returns the frame answering it.
    pub fn settle(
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
pub fn admit_sequenced_write(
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
        InputDecision::Reject(reason) => Err(Some(name_sequenced_frame(
            input_error_message(reason.as_str()),
            key,
            seq,
        ))),
        other => Err(other
            .to_server_control(key)
            .map(|control| server_control_message(&control))),
    }
}

/// Runs the write of an admitted sequenced frame of `len` bytes and returns its `inputAck`, or the
/// `inputReset` of an epoch made ambiguous by a failed, timed-out or abandoned write.
pub async fn run_sequenced_write<E>(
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

/// Input fencing (todo 12): the ownership check runs before `inputAckV1`
/// sequence admission, so a refused numbered frame does not consume its
/// sequence number. Terminal reports are exempt (always admitted, never
/// acquire). Returns the `inputHeld` refusal frame when another device holds.
pub fn input_fence_refusal_message(
    device: &crate::remote::input_fence::InputDevice,
    session_id: &str,
    data: &[u8],
) -> Option<Message> {
    use crate::remote::input_fence::{classify_input, input_fence, InputFenceVerdict};
    match input_fence()
        .lock()
        .admit_and_note(session_id, device, classify_input(data))
    {
        InputFenceVerdict::Admitted { .. } => None,
        InputFenceVerdict::Held { holder } => Some(Message::Text(
            serde_json::json!({
                "type": crate::remote::input_fence::INPUT_HELD_MESSAGE,
                "sessionId": session_id,
                "code": crate::remote::input_fence::INPUT_HELD_CODE,
                "holder": crate::remote::input_fence::input_held_details(&holder),
            })
            .to_string()
            .into(),
        )),
    }
}

/// The input fence for one sequenced frame. A replay of an admitted sequence writes nothing, so
/// it passes to admission for its ACK. A refusal names the frame, so the client can tell it from a
/// stale one, and retires the frame's epoch: the refused bytes are never admitted later.
fn sequenced_fence_refusal_message(
    device: &crate::remote::input_fence::InputDevice,
    session_id: &str,
    data: &[u8],
    key: &crate::remote::input_ack::InputStreamKey,
    seq: u64,
) -> Option<Message> {
    if input_ack_authority().lock().has_accepted(key, seq) {
        return None;
    }
    let refusal = input_fence_refusal_message(device, session_id, data)?;
    input_ack_authority().lock().refuse(key);
    Some(name_sequenced_frame(refusal, key, seq))
}

/// Adds the `inputEpoch` / `inputSeq` of the frame that `answer` refuses.
fn name_sequenced_frame(
    answer: Message,
    key: &crate::remote::input_ack::InputStreamKey,
    seq: u64,
) -> Message {
    let Message::Text(text) = &answer else {
        return answer;
    };
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Object(mut fields)) => {
            fields.insert("inputEpoch".into(), key.input_epoch.into());
            fields.insert("inputSeq".into(), seq.into());
            Message::Text(serde_json::Value::Object(fields).to_string().into())
        }
        _ => answer,
    }
}

/// Input fencing (todo 12): the takeover action from the indicator. The device takes the input
/// right from its current holder and learns who now holds it (itself), so every socket can
/// refresh its indicator. Returns the `inputOwnership` answer frame.
pub fn input_takeover_message(
    device: &crate::remote::input_fence::InputDevice,
    session_id: &str,
) -> Message {
    use crate::remote::input_fence::{input_fence, input_held_details};
    let previous = input_fence().lock().takeover(session_id, device);
    Message::Text(
        serde_json::json!({
            "type": "inputOwnership",
            "sessionId": session_id,
            "holder": {
                "device": device.label(),
                "kind": device.kind(),
                "previous": previous.map(|h| input_held_details(&h)),
            },
        })
        .to_string()
        .into(),
    )
}

/// Writes one `remoteWrite` that arrived on an SSH terminal socket with sequenced input on and
/// returns the frame answering it.
///
/// A frame without `input_seq` takes the unchanged generation-fenced path ([`ssh_control`]) and is
/// answered with nothing. A sequenced frame is admitted by [`input_ack_authority`] against the
/// incarnation of the session's current recovery generation, written with the generation the client
/// chose (the runtime still fences it atomically), and committed or made ambiguous exactly like a
/// local PTY's. The input fence runs before admission (todo 12).
pub async fn ssh_remote_write(
    backend: &Arc<dyn RemoteSessionBackend>,
    session_id: &str,
    control: &ClientControlMessage,
    recovery_state: &parking_lot::RwLock<Option<RemoteRecoveryStatus>>,
    device: &crate::remote::input_fence::InputDevice,
) -> Option<Message> {
    use crate::remote::input_ack::RemoteWriteRoute;
    let (generation, data, key, seq, payload_sha256) =
        match crate::remote::input_ack::route_remote_write(control, session_id)? {
            Err(reason) => return Some(input_error_message(reason.as_str())),
            Ok(RemoteWriteRoute::Legacy { data, .. }) => {
                if let Some(refusal) =
                    input_fence_refusal_message(device, session_id, data.as_bytes())
                {
                    return Some(refusal);
                }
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
    // Input fence before sequence admission (todo 12): a refused frame does not consume its seq.
    if let Some(refusal) =
        sequenced_fence_refusal_message(device, session_id, data.as_bytes(), &key, seq)
    {
        return Some(refusal);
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
pub async fn local_remote_write(
    state: &RemoteGatewayState,
    session_id: &str,
    control: &ClientControlMessage,
    device: &crate::remote::input_fence::InputDevice,
) -> Option<Message> {
    use crate::remote::input_ack::RemoteWriteRoute;
    // Input fence before sequence admission (todo 12): a refused frame does not consume its seq.
    let (data, sequenced) = match crate::remote::input_ack::route_remote_write(control, session_id)?
    {
        Err(reason) => return Some(input_error_message(reason.as_str())),
        Ok(RemoteWriteRoute::Legacy { generation, data }) => {
            if generation != LOCAL_INPUT_GENERATION {
                return None;
            }
            if let Some(refusal) = input_fence_refusal_message(device, session_id, data.as_bytes())
            {
                return Some(refusal);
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
            if let Some(refusal) =
                sequenced_fence_refusal_message(device, session_id, data.as_bytes(), &key, seq)
            {
                return Some(refusal);
            }
            if let Err(answer) =
                admit_sequenced_write(&key, seq, data, payload_sha256, &live_incarnation)
            {
                return answer;
            }
            (data, Some((key, seq)))
        }
    };
    agent_control_service::note_raw_write(&state.agent_events, session_id, data.as_bytes());
    agent_control_service::note_human_keystrokes_bytes(session_id, data.as_bytes());
    note_remote_input(state, data.as_bytes());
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

pub fn terminal_outcome_message(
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
pub fn input_ack_authority(
) -> &'static parking_lot::Mutex<crate::remote::input_ack::InputAckAuthority> {
    static AUTHORITY: std::sync::LazyLock<
        parking_lot::Mutex<crate::remote::input_ack::InputAckAuthority>,
    > = std::sync::LazyLock::new(Default::default);
    &AUTHORITY
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::input_fence::{InputDevice, InputFence, InputKind};

    fn desktop() -> InputDevice {
        InputDevice::LocalClient(4242)
    }

    fn phone() -> InputDevice {
        InputDevice::PairedDevice("phone-1".into())
    }

    /// First-come input succeeds; the other device is refused with the holder named, and the
    /// refused bytes are never admitted (the fence stays with the holder).
    #[test]
    fn first_come_input_succeeds_other_device_is_held() {
        let mut fence = InputFence::default();
        assert!(matches!(
            fence.admit_and_note("s-1", &phone(), InputKind::Typing),
            crate::remote::input_fence::InputFenceVerdict::Admitted { acquired: true }
        ));
        let verdict = fence.admit_and_note("s-1", &desktop(), InputKind::Typing);
        match verdict {
            crate::remote::input_fence::InputFenceVerdict::Held { holder } => {
                assert_eq!(holder.kind, "device");
            }
            other => panic!("expected held, got {other:?}"),
        }
        assert_eq!(
            fence.holder("s-1").expect("holder").device,
            "device phone-1"
        );
    }

    /// The socket-level refusal helper answers the `inputHeld` frame for a held device and none
    /// for the holder. It consults the shared process fence, so the holder is staged there.
    #[test]
    fn refusal_message_frames_held_write_and_passes_holder() {
        use crate::remote::input_fence::{input_fence, InputDevice};
        let session = "refusal-frame-session";
        let phone_dev = InputDevice::PairedDevice("phone-frame".into());
        let desktop_dev = InputDevice::LocalClient(9999);
        input_fence()
            .lock()
            .admit_and_note(session, &phone_dev, InputKind::Typing);
        // The holder types through (no refusal frame).
        assert!(input_fence_refusal_message(&phone_dev, session, b"x").is_none());
        // The held desktop gets an `inputHeld` frame naming the phone.
        let frame = input_fence_refusal_message(&desktop_dev, session, b"x");
        let text = match frame {
            Some(Message::Text(text)) => text,
            other => panic!("expected inputHeld frame, got {other:?}"),
        };
        let value: serde_json::Value = serde_json::from_str(&text).expect("parse frame");
        assert_eq!(
            value["type"],
            crate::remote::input_fence::INPUT_HELD_MESSAGE
        );
        assert_eq!(value["code"], crate::remote::input_fence::INPUT_HELD_CODE);
        input_fence().lock().release(session, &phone_dev);
    }

    /// A held phone's DSR/CPR/kitty query is still answered (admitted) and the holder never
    /// changes: terminal reports are exempt and never acquire or extend the right.
    #[test]
    fn held_phone_query_replies_still_answered_holder_unchanged() {
        let mut fence = InputFence::default();
        fence.admit_and_note("s-1", &desktop(), InputKind::Typing);
        for reply in [&b"\x1b[6n"[..], b"\x1b[24;80R", b"\x1b[?1u"] {
            let kind = crate::remote::input_fence::classify_input(reply);
            assert_eq!(kind, InputKind::TerminalReport);
            assert!(matches!(
                fence.admit_and_note("s-1", &phone(), kind),
                crate::remote::input_fence::InputFenceVerdict::Admitted { acquired: false }
            ));
        }
        assert_eq!(
            fence.holder("s-1").expect("holder").device,
            "desktop (4242)"
        );
    }

    /// A non-holder's interrupt goes through the same typing check and is refused, so the Ctrl-C
    /// never reaches the program.
    #[test]
    fn non_holder_interrupt_is_held() {
        let mut fence = InputFence::default();
        fence.admit_and_note("s-1", &phone(), InputKind::Typing);
        assert!(matches!(
            fence.admit_and_note("s-1", &desktop(), InputKind::Typing),
            crate::remote::input_fence::InputFenceVerdict::Held { .. }
        ));
    }

    /// A phone holding an SSH session blocks the desktop's RemoteWrite (the same registry fences
    /// every transport), and the takeover moves the right so the desktop types again.
    #[test]
    fn phone_holding_ssh_blocks_desktop_then_takeover_frees_it() {
        let mut fence = InputFence::default();
        fence.admit_and_note("ssh-session", &phone(), InputKind::Typing);
        assert!(matches!(
            fence.admit_and_note("ssh-session", &desktop(), InputKind::Typing),
            crate::remote::input_fence::InputFenceVerdict::Held { .. }
        ));
        let previous = fence.takeover("ssh-session", &desktop());
        assert!(previous.is_some());
        assert!(matches!(
            fence.admit_and_note("ssh-session", &desktop(), InputKind::Typing),
            crate::remote::input_fence::InputFenceVerdict::Admitted { acquired: false }
        ));
    }

    /// A refused numbered frame is named in the refusal, is never admitted afterwards (not even
    /// once the right is free), and typing goes on at the next epoch.
    #[test]
    fn refused_sequenced_frame_retires_its_epoch_without_wedging_typing() {
        use crate::remote::input_ack::InputStreamKey;
        use crate::remote::input_fence::input_fence;
        use sha2::{Digest, Sha256};

        let session = "refused-epoch-session";
        let key = |epoch| InputStreamKey {
            client_instance_id: "refused-epoch-client".into(),
            backend_session_id: session.into(),
            pty_incarnation: "inc-1".into(),
            input_epoch: epoch,
        };
        let admit = |epoch, seq, data: &str| {
            let digest: String = Sha256::digest(data.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            admit_sequenced_write(&key(epoch), seq, data, &digest, "inc-1")
        };
        let fence = |device: &InputDevice, epoch, seq| {
            sequenced_fence_refusal_message(device, session, b"x", &key(epoch), seq)
        };
        let json = |message: Option<Message>| -> serde_json::Value {
            match message {
                Some(Message::Text(text)) => serde_json::from_str(&text).expect("json frame"),
                other => panic!("expected a text frame, got {other:?}"),
            }
        };
        let typist = InputDevice::PairedDevice("refused-epoch-phone".into());
        let other = InputDevice::LocalClient(7777);

        assert!(fence(&typist, 1, 1).is_none());
        assert!(admit(1, 1, "a").is_ok());
        input_fence().lock().takeover(session, &other);

        // A replay of the admitted frame is still answered by admission, not refused.
        assert!(fence(&typist, 1, 1).is_none());
        let refusal = json(fence(&typist, 1, 2));
        assert_eq!(refusal["code"], crate::remote::input_fence::INPUT_HELD_CODE);
        assert_eq!(
            (&refusal["inputEpoch"], &refusal["inputSeq"]),
            (&1.into(), &2.into())
        );

        input_fence().lock().takeover(session, &typist);
        let replay = json(admit(1, 2, "\r").expect_err("a refused frame is never written"));
        assert_eq!(replay["type"], "inputReset");
        assert_eq!(replay["reason"], "inputRefused");
        assert_eq!(replay["nextEpoch"], 2);
        assert!(admit(2, 1, "b").is_ok());
        input_fence().lock().release(session, &typist);
    }

    /// The `inputHeld` refusal frame carries the stable code and the takeover action.
    #[test]
    fn input_held_frame_names_holder_and_takeover_action() {
        let holder = crate::remote::input_fence::InputHolder {
            device: "device phone-1".into(),
            kind: "device".into(),
            idle_remaining_secs: 7,
        };
        let details = crate::remote::input_fence::input_held_details(&holder);
        assert_eq!(details["code"], crate::remote::input_fence::INPUT_HELD_CODE);
        assert_eq!(details["action"], "takeover");
        assert_eq!(details["holder"], "device phone-1");
    }
}
