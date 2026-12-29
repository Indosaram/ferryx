//! Terminal socket wire frames and server control messages.

use super::*;

pub const REMOTE_TERMINAL_METADATA_PREFIX: &[u8] = b"\x1b]777;ferryx;";

pub const REMOTE_TERMINAL_METADATA_TERMINATOR: u8 = 0x07;

pub const REMOTE_TERMINAL_HARD_RESET: &[u8] = b"\x1bc";

pub const REMOTE_GRID_MAX_COLS: u16 = 512;

pub const REMOTE_GRID_MAX_ROWS: u16 = 256;

pub const MACHINE_GRID_FRAME_MAX_BYTES: usize = 128 * 1024;

pub const WS_HEADER_BYTES: usize = 10;

/// One deferred-history frame. Well under a frame's 1 MiB cap and the output budget, so a
/// chunk never crowds live output out: it is sent only while no live output is queued.
pub const MACHINE_HISTORY_CHUNK_BYTES: usize = 256 * 1024;

// Wire budget and resident memory invariant:
// 1. Wire transmission: Each serialized grid frame is bounded by 128 KiB
//    including WebSocket frame header overhead (`WS_HEADER_BYTES = 10`). Every
//    emitted text frame charges its wire size (`text.len() + 10`) against
//    `MachineReceiver`'s 1 MiB semaphore budget until flushed to the wire. A frame
//    that finds the budget full of queued output is sent uncharged: at most one is
//    in flight per viewer, and the overflow that follows only resynchronizes it.
// 2. Resident mirror memory: `RemoteTerminalMirror` retains baseline runs in
//    `last_lines` for differential encoding, strictly bounded by the geometry
//    ceiling (`REMOTE_GRID_MAX_COLS = 512` x `REMOTE_GRID_MAX_ROWS = 256`), while
//    `NativeTerminal` internal engine allocations remain bounded by its 32 MiB policy.
pub fn machine_grid_text(frame: &RemoteGridFrame) -> Result<String, ()> {
    let text = serde_json::to_string(frame).map_err(|_| ())?;
    if text
        .len()
        .checked_add(WS_HEADER_BYTES)
        .is_none_or(|total| total > MACHINE_GRID_FRAME_MAX_BYTES)
    {
        return Err(());
    }
    Ok(text)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTerminalFrameMetadata {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sequence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_after_sequence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_from_sequence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_sequence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_sequence: Option<String>,
}

pub fn encode_remote_terminal_output_frame(chunk: &OutputChunk) -> Vec<u8> {
    encode_remote_terminal_frame(
        RemoteTerminalFrameMetadata {
            kind: if chunk.replay_gap.is_some() {
                "replayGap"
            } else {
                "output"
            }
            .into(),
            sequence: Some(chunk.sequence.to_string()),
            requested_after_sequence: chunk
                .replay_gap
                .as_ref()
                .map(|gap| gap.requested_after_sequence.to_string()),
            available_from_sequence: chunk
                .replay_gap
                .as_ref()
                .map(|gap| gap.available_from_sequence.to_string()),
            start_sequence: None,
            end_sequence: None,
        },
        &chunk.bytes,
        chunk.replay_gap.is_some(),
    )
}

pub fn encode_remote_terminal_snapshot_frame(
    snapshot: &AttachmentSnapshot,
    force_boundary: bool,
) -> Vec<u8> {
    let gap = snapshot.gap.as_ref();
    encode_remote_terminal_frame(
        RemoteTerminalFrameMetadata {
            kind: if gap.is_some() {
                "replayGap".into()
            } else {
                "replay".into()
            },
            sequence: snapshot
                .history_end_sequence
                .map(|sequence| sequence.to_string()),
            requested_after_sequence: gap.map(|gap| gap.requested_after_sequence.to_string()),
            available_from_sequence: gap.map(|gap| gap.available_from_sequence.to_string()),
            start_sequence: snapshot
                .history_start_sequence
                .map(|sequence| sequence.to_string()),
            end_sequence: snapshot
                .history_end_sequence
                .map(|sequence| sequence.to_string()),
        },
        &snapshot.history,
        force_boundary || gap.is_some(),
    )
}

pub fn encode_remote_terminal_frame(
    metadata: RemoteTerminalFrameMetadata,
    payload: &[u8],
    reset: bool,
) -> Vec<u8> {
    let metadata =
        serde_json::to_vec(&metadata).expect("remote terminal frame metadata serializes");
    let mut frame = Vec::with_capacity(
        REMOTE_TERMINAL_METADATA_PREFIX.len()
            + metadata.len()
            + 1
            + if reset {
                REMOTE_TERMINAL_HARD_RESET.len()
            } else {
                0
            }
            + payload.len(),
    );
    frame.extend_from_slice(REMOTE_TERMINAL_METADATA_PREFIX);
    frame.extend_from_slice(&metadata);
    frame.push(REMOTE_TERMINAL_METADATA_TERMINATOR);
    if reset {
        frame.extend_from_slice(REMOTE_TERMINAL_HARD_RESET);
    }
    frame.extend_from_slice(payload);
    frame
}

pub async fn recover_remote_terminal_attachment(
    session_backend: &Arc<dyn RemoteSessionBackend>,
    session_id: &str,
    last_emitted_sequence: Option<u64>,
) -> Result<SessionAttachment, String> {
    session_backend
        .attach_with_sequence(session_id, Some(last_emitted_sequence.unwrap_or(0)))
        .await
}

pub fn recovery_message(status: RemoteRecoveryStatus) -> Message {
    Message::Text(
        serde_json::to_string(
            &crate::remote::protocol::ServerControlMessage::RemoteStatus {
                state: status.state,
                generation: status.generation.to_string(),
            },
        )
        .expect("recovery status serializes")
        .into(),
    )
}

/// The `remoteStatus` an SSH terminal socket sends for `status`: with sequenced input on, it also
/// advertises `inputAckV1` on the incarnation [`ssh_input_incarnation`] derives from the status's
/// generation, so a reconnect that moves the generation resets the client's input stream.
pub fn terminal_status_message(status: RemoteRecoveryStatus, input_ack: bool) -> Message {
    if !input_ack {
        return recovery_message(status);
    }
    input_ack_status_message(
        status.state,
        status.generation.to_string(),
        &ssh_input_incarnation(status.generation),
    )
}

pub fn grid_text_message(frame: RemoteGridFrame) -> Message {
    let text = serde_json::to_string(&frame).expect("remote grid frame serializes");
    Message::Text(text.into())
}

pub fn server_control_message(control: &crate::remote::protocol::ServerControlMessage) -> Message {
    Message::Text(
        serde_json::to_string(control)
            .expect("server control message serializes")
            .into(),
    )
}

pub fn input_error_message(code: &str) -> Message {
    server_control_message(&crate::remote::protocol::ServerControlMessage::Error {
        message: code.to_owned(),
    })
}

/// The `remoteStatus` a local PTY socket sends a client that asked for sequenced input: connected
/// at [`LOCAL_INPUT_GENERATION`], advertising `inputAckV1` on `pty_incarnation`.
pub fn local_input_status_message(pty_incarnation: &str) -> Message {
    input_ack_status_message(
        crate::terminal::remote::RemoteConnectionState::Connected,
        LOCAL_INPUT_GENERATION.to_owned(),
        pty_incarnation,
    )
}

/// A `remoteStatus` at `state` and `generation` advertising `inputAckV1` on `pty_incarnation`.
pub fn input_ack_status_message(
    state: crate::terminal::remote::RemoteConnectionState,
    generation: String,
    pty_incarnation: &str,
) -> Message {
    let mut status = serde_json::to_value(
        crate::remote::protocol::ServerControlMessage::RemoteStatus { state, generation },
    )
    .expect("remote status serializes");
    if let Some(fields) = status.as_object_mut() {
        fields.insert(
            "capabilities".into(),
            serde_json::json!([crate::daemon::protocol::INPUT_ACK_V1]),
        );
        fields.insert("ptyIncarnation".into(), pty_incarnation.into());
    }
    Message::Text(status.to_string().into())
}
