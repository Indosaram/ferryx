//! Pure v1 (20-byte header) and v2 (20-byte header + 32-byte gap fields) terminal output
//! frame encode/decode kernel extracted from `src-tauri/src/ipc/terminal.rs`.

use std::fmt;

pub const TERMINAL_OUTPUT_FRAME_VERSION: u8 = 1;
pub const TERMINAL_OUTPUT_FRAME_VERSION_V2: u8 = 2;
pub const TERMINAL_OUTPUT_FRAME_FIXED_BYTES: usize = 20;
pub const TERMINAL_OUTPUT_FRAME_HAS_SEQUENCE: u8 = 1 << 0;
pub const TERMINAL_OUTPUT_FRAME_HAS_DAEMON_EPOCH: u8 = 1 << 1;
pub const TERMINAL_OUTPUT_FRAME_HAS_GAP: u8 = 1 << 2;
pub const TERMINAL_OUTPUT_FRAME_GAP_BYTES: usize = 32;

/// Replay-gap metadata encoded as four little-endian `u64` values (32 bytes) in v2 frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalReplayGapFields {
    pub requested_after_sequence: u64,
    pub available_from_sequence: u64,
    pub start_sequence: u64,
    pub end_sequence: u64,
}

/// Decoded zero-copy view over a v1 or v2 terminal output frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedTerminalOutputFrame<'a> {
    pub version: u8,
    pub flags: u8,
    pub session_id: &'a str,
    pub sequence: Option<u64>,
    pub daemon_epoch: Option<u64>,
    pub gap: Option<TerminalReplayGapFields>,
    pub data: &'a [u8],
}

/// Structured errors returned when decoding malformed or truncated frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameDecodeError {
    TruncatedHeader { actual: usize, expected: usize },
    UnsupportedVersion(u8),
    TruncatedSessionId { actual: usize, expected: usize },
    InvalidSessionIdUtf8,
    MissingGapFlagForV2,
    UnexpectedGapFlagForV1,
    TruncatedGapFields { actual: usize, expected: usize },
}

impl fmt::Display for FrameDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedHeader { actual, expected } => {
                write!(
                    f,
                    "truncated frame header: got {actual} bytes, expected at least {expected}"
                )
            }
            Self::UnsupportedVersion(v) => write!(f, "unsupported frame version: {v}"),
            Self::TruncatedSessionId { actual, expected } => {
                write!(
                    f,
                    "truncated session_id: got {actual} bytes, expected {expected}"
                )
            }
            Self::InvalidSessionIdUtf8 => write!(f, "session_id is not valid UTF-8"),
            Self::MissingGapFlagForV2 => {
                write!(f, "v2 frame is missing TERMINAL_OUTPUT_FRAME_HAS_GAP flag")
            }
            Self::UnexpectedGapFlagForV1 => write!(
                f,
                "v1 frame unexpectedly sets TERMINAL_OUTPUT_FRAME_HAS_GAP flag"
            ),
            Self::TruncatedGapFields { actual, expected } => {
                write!(
                    f,
                    "truncated v2 gap fields: got {actual} bytes, expected {expected}"
                )
            }
        }
    }
}

impl std::error::Error for FrameDecodeError {}

/// Encodes a terminal output frame using v1 when `gap` is `None`, or v2 when `gap` is `Some`.
/// Returns `None` if `session_id.len()` exceeds `u16::MAX`.
pub fn encode_terminal_output_frame(
    session_id: &str,
    data: &[u8],
    sequence: Option<u64>,
    daemon_epoch: Option<u64>,
    gap: Option<TerminalReplayGapFields>,
) -> Option<Vec<u8>> {
    let session_id = session_id.as_bytes();
    let session_id_len = u16::try_from(session_id.len()).ok()?;
    let mut flags = 0u8;
    if sequence.is_some() {
        flags |= TERMINAL_OUTPUT_FRAME_HAS_SEQUENCE;
    }
    if daemon_epoch.is_some() {
        flags |= TERMINAL_OUTPUT_FRAME_HAS_DAEMON_EPOCH;
    }
    if gap.is_some() {
        flags |= TERMINAL_OUTPUT_FRAME_HAS_GAP;
    }

    let version = if gap.is_some() {
        TERMINAL_OUTPUT_FRAME_VERSION_V2
    } else {
        TERMINAL_OUTPUT_FRAME_VERSION
    };
    let gap_len = if gap.is_some() {
        TERMINAL_OUTPUT_FRAME_GAP_BYTES
    } else {
        0
    };

    let mut frame = Vec::with_capacity(
        TERMINAL_OUTPUT_FRAME_FIXED_BYTES + session_id.len() + gap_len + data.len(),
    );
    frame.push(version);
    frame.push(flags);
    frame.extend_from_slice(&session_id_len.to_le_bytes());
    frame.extend_from_slice(&sequence.unwrap_or_default().to_le_bytes());
    frame.extend_from_slice(&daemon_epoch.unwrap_or_default().to_le_bytes());
    frame.extend_from_slice(session_id);
    if let Some(gap) = gap {
        frame.extend_from_slice(&gap.requested_after_sequence.to_le_bytes());
        frame.extend_from_slice(&gap.available_from_sequence.to_le_bytes());
        frame.extend_from_slice(&gap.start_sequence.to_le_bytes());
        frame.extend_from_slice(&gap.end_sequence.to_le_bytes());
    }
    frame.extend_from_slice(data);
    Some(frame)
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Option<u64> {
    let end = offset.checked_add(8)?;
    let slice = bytes.get(offset..end)?;
    let mut arr = [0u8; 8];
    arr.copy_from_slice(slice);
    Some(u64::from_le_bytes(arr))
}

/// Decodes a v1 or v2 terminal output frame without panicking on any byte slice.
pub fn decode_terminal_output_frame(
    frame: &[u8],
) -> Result<DecodedTerminalOutputFrame<'_>, FrameDecodeError> {
    if frame.len() < TERMINAL_OUTPUT_FRAME_FIXED_BYTES {
        return Err(FrameDecodeError::TruncatedHeader {
            actual: frame.len(),
            expected: TERMINAL_OUTPUT_FRAME_FIXED_BYTES,
        });
    }

    let version = frame[0];
    let flags = frame[1];
    let session_id_len = u16::from_le_bytes([frame[2], frame[3]]) as usize;
    let raw_sequence = read_u64_le(frame, 4).ok_or(FrameDecodeError::TruncatedHeader {
        actual: frame.len(),
        expected: TERMINAL_OUTPUT_FRAME_FIXED_BYTES,
    })?;
    let raw_epoch = read_u64_le(frame, 12).ok_or(FrameDecodeError::TruncatedHeader {
        actual: frame.len(),
        expected: TERMINAL_OUTPUT_FRAME_FIXED_BYTES,
    })?;

    let has_gap = (flags & TERMINAL_OUTPUT_FRAME_HAS_GAP) != 0;
    match version {
        TERMINAL_OUTPUT_FRAME_VERSION => {
            if has_gap {
                return Err(FrameDecodeError::UnexpectedGapFlagForV1);
            }
        }
        TERMINAL_OUTPUT_FRAME_VERSION_V2 => {
            if !has_gap {
                return Err(FrameDecodeError::MissingGapFlagForV2);
            }
        }
        other => return Err(FrameDecodeError::UnsupportedVersion(other)),
    }

    let session_start = TERMINAL_OUTPUT_FRAME_FIXED_BYTES;
    let session_end =
        session_start
            .checked_add(session_id_len)
            .ok_or(FrameDecodeError::TruncatedSessionId {
                actual: frame.len().saturating_sub(session_start),
                expected: session_id_len,
            })?;
    if frame.len() < session_end {
        return Err(FrameDecodeError::TruncatedSessionId {
            actual: frame.len().saturating_sub(session_start),
            expected: session_id_len,
        });
    }
    let session_id = std::str::from_utf8(&frame[session_start..session_end])
        .map_err(|_| FrameDecodeError::InvalidSessionIdUtf8)?;

    let (gap, data_start) = if has_gap {
        let gap_end = session_end
            .checked_add(TERMINAL_OUTPUT_FRAME_GAP_BYTES)
            .ok_or(FrameDecodeError::TruncatedGapFields {
                actual: frame.len().saturating_sub(session_end),
                expected: TERMINAL_OUTPUT_FRAME_GAP_BYTES,
            })?;
        if frame.len() < gap_end {
            return Err(FrameDecodeError::TruncatedGapFields {
                actual: frame.len().saturating_sub(session_end),
                expected: TERMINAL_OUTPUT_FRAME_GAP_BYTES,
            });
        }
        let requested_after_sequence =
            read_u64_le(frame, session_end).ok_or(FrameDecodeError::TruncatedGapFields {
                actual: frame.len().saturating_sub(session_end),
                expected: TERMINAL_OUTPUT_FRAME_GAP_BYTES,
            })?;
        let available_from_sequence =
            read_u64_le(frame, session_end + 8).ok_or(FrameDecodeError::TruncatedGapFields {
                actual: frame.len().saturating_sub(session_end),
                expected: TERMINAL_OUTPUT_FRAME_GAP_BYTES,
            })?;
        let start_sequence =
            read_u64_le(frame, session_end + 16).ok_or(FrameDecodeError::TruncatedGapFields {
                actual: frame.len().saturating_sub(session_end),
                expected: TERMINAL_OUTPUT_FRAME_GAP_BYTES,
            })?;
        let end_sequence =
            read_u64_le(frame, session_end + 24).ok_or(FrameDecodeError::TruncatedGapFields {
                actual: frame.len().saturating_sub(session_end),
                expected: TERMINAL_OUTPUT_FRAME_GAP_BYTES,
            })?;
        (
            Some(TerminalReplayGapFields {
                requested_after_sequence,
                available_from_sequence,
                start_sequence,
                end_sequence,
            }),
            gap_end,
        )
    } else {
        (None, session_end)
    };

    let sequence = ((flags & TERMINAL_OUTPUT_FRAME_HAS_SEQUENCE) != 0).then_some(raw_sequence);
    let daemon_epoch = ((flags & TERMINAL_OUTPUT_FRAME_HAS_DAEMON_EPOCH) != 0).then_some(raw_epoch);

    Ok(DecodedTerminalOutputFrame {
        version,
        flags,
        session_id,
        sequence,
        daemon_epoch,
        gap,
        data: &frame[data_start..],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_v1_frame() {
        let frame = encode_terminal_output_frame("sess-1", b"hello", Some(42), Some(99), None)
            .expect("encode v1");
        let decoded = decode_terminal_output_frame(&frame).expect("decode v1");
        assert_eq!(decoded.version, TERMINAL_OUTPUT_FRAME_VERSION);
        assert_eq!(decoded.session_id, "sess-1");
        assert_eq!(decoded.sequence, Some(42));
        assert_eq!(decoded.daemon_epoch, Some(99));
        assert_eq!(decoded.gap, None);
        assert_eq!(decoded.data, b"hello");
    }

    #[test]
    fn roundtrip_v2_gap_frame() {
        let gap = TerminalReplayGapFields {
            requested_after_sequence: 10,
            available_from_sequence: 20,
            start_sequence: 20,
            end_sequence: 25,
        };
        let frame = encode_terminal_output_frame("sess-2", b"world", Some(26), Some(7), Some(gap))
            .expect("encode v2");
        let decoded = decode_terminal_output_frame(&frame).expect("decode v2");
        assert_eq!(decoded.version, TERMINAL_OUTPUT_FRAME_VERSION_V2);
        assert_eq!(decoded.session_id, "sess-2");
        assert_eq!(decoded.sequence, Some(26));
        assert_eq!(decoded.daemon_epoch, Some(7));
        assert_eq!(decoded.gap, Some(gap));
        assert_eq!(decoded.data, b"world");
    }

    #[test]
    fn reject_truncated_v1_and_v2_frames() {
        assert_eq!(
            decode_terminal_output_frame(&[1u8; 10]),
            Err(FrameDecodeError::TruncatedHeader {
                actual: 10,
                expected: 20
            })
        );

        let v1 = encode_terminal_output_frame("sess-1", b"ok", Some(1), None, None).unwrap();
        let v1_truncated_sid = &v1[..TERMINAL_OUTPUT_FRAME_FIXED_BYTES + 2];
        assert_eq!(
            decode_terminal_output_frame(v1_truncated_sid),
            Err(FrameDecodeError::TruncatedSessionId {
                actual: 2,
                expected: 6
            })
        );

        let gap = TerminalReplayGapFields {
            requested_after_sequence: 1,
            available_from_sequence: 5,
            start_sequence: 5,
            end_sequence: 6,
        };
        let v2 = encode_terminal_output_frame("s", b"x", Some(7), None, Some(gap)).unwrap();
        let v2_truncated_gap = &v2[..TERMINAL_OUTPUT_FRAME_FIXED_BYTES + 1 + 12];
        assert_eq!(
            decode_terminal_output_frame(v2_truncated_gap),
            Err(FrameDecodeError::TruncatedGapFields {
                actual: 12,
                expected: 32
            })
        );
    }

    #[test]
    fn reject_version_flag_mismatches() {
        let mut frame = [0u8; TERMINAL_OUTPUT_FRAME_FIXED_BYTES];
        frame[0] = 99;
        assert_eq!(
            decode_terminal_output_frame(&frame),
            Err(FrameDecodeError::UnsupportedVersion(99))
        );

        frame[0] = TERMINAL_OUTPUT_FRAME_VERSION;
        frame[1] = TERMINAL_OUTPUT_FRAME_HAS_GAP;
        assert_eq!(
            decode_terminal_output_frame(&frame),
            Err(FrameDecodeError::UnexpectedGapFlagForV1)
        );

        frame[0] = TERMINAL_OUTPUT_FRAME_VERSION_V2;
        frame[1] = 0;
        assert_eq!(
            decode_terminal_output_frame(&frame),
            Err(FrameDecodeError::MissingGapFlagForV2)
        );
    }
}
