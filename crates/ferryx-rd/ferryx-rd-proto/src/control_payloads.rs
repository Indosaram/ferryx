//! Control ownership and stream state payloads. Integers are big-endian.

use crate::{
    codec::{push_str_u16_be, push_str_u8, Decoder},
    control::decode_bool,
    CodecError, WireCodec,
};

pub const MAX_CONTROL_OWNER_ID_BYTES: usize = u8::MAX as usize;
pub const MAX_STREAM_STATE_REASON_BYTES: usize = 256;

fn push_owner_id(output: &mut Vec<u8>, owner_id: &str) -> Result<(), CodecError> {
    push_str_u8(
        output,
        owner_id,
        "control owner ID",
        MAX_CONTROL_OWNER_ID_BYTES,
    )
}

fn decode_owner_id(decoder: &mut Decoder<'_>) -> Result<String, CodecError> {
    decoder.str_u8("control owner ID", MAX_CONTROL_OWNER_ID_BYTES)
}

/// A viewer asks to become the one that sends input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TakeControlRequest {}

impl WireCodec for TakeControlRequest {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        Ok(Vec::new())
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        Decoder::new(input).finish("take control request")?;
        Ok(Self {})
    }
}

/// Whether the viewer got control, and who owns it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakeControlResponse {
    pub granted: bool,
    pub owner_id: String,
}

impl WireCodec for TakeControlResponse {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let mut output = vec![u8::from(self.granted)];
        push_owner_id(&mut output, &self.owner_id)?;
        Ok(output)
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let granted = decode_bool(&mut decoder, "take control granted")?;
        let owner_id = decode_owner_id(&mut decoder)?;
        decoder.finish("take control response")?;
        Ok(Self { granted, owner_id })
    }
}

/// The viewer that owns input gives it up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReleaseControlRequest {}

impl WireCodec for ReleaseControlRequest {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        Ok(Vec::new())
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        Decoder::new(input).finish("release control request")?;
        Ok(Self {})
    }
}

/// Whether control moved on to another viewer: false when the viewer did not own it, or when no
/// other one may drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseControlResponse {
    pub released: bool,
}

impl WireCodec for ReleaseControlResponse {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        Ok(vec![u8::from(self.released)])
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let released = decode_bool(&mut decoder, "release control released")?;
        decoder.finish("release control response")?;
        Ok(Self { released })
    }
}

/// Tells each viewer who owns input after a change. An empty `owner_id` means nobody does.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ControlOwnerChanged {
    pub owner_id: String,
    pub is_you: bool,
}

impl WireCodec for ControlOwnerChanged {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let mut output = Vec::new();
        push_owner_id(&mut output, &self.owner_id)?;
        output.push(u8::from(self.is_you));
        Ok(output)
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let owner_id = decode_owner_id(&mut decoder)?;
        let is_you = decode_bool(&mut decoder, "control owner is you")?;
        decoder.finish("control owner change")?;
        Ok(Self { owner_id, is_you })
    }
}

/// The path that carries media.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum StreamPath {
    Direct = 0,
    Relay = 1,
}

impl StreamPath {
    pub fn from_u8(value: u8) -> Result<Self, CodecError> {
        match value {
            0 => Ok(Self::Direct),
            1 => Ok(Self::Relay),
            value => Err(CodecError::InvalidTag {
                field: "stream path",
                value,
            }),
        }
    }
}

/// The current media path and why it is in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamStateUpdate {
    pub path: StreamPath,
    pub reason: String,
}

impl WireCodec for StreamStateUpdate {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let mut output = vec![self.path as u8];
        push_str_u16_be(
            &mut output,
            &self.reason,
            "stream state reason",
            MAX_STREAM_STATE_REASON_BYTES,
        )?;
        Ok(output)
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let path = StreamPath::from_u8(decoder.u8("stream path")?)?;
        let reason = decoder.str_u16_be("stream state reason", MAX_STREAM_STATE_REASON_BYTES)?;
        decoder.finish("stream state update")?;
        Ok(Self { path, reason })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{codec::assert_exact_codec, ControlMessage, ControlMessageType};

    #[test]
    fn control_ownership_and_stream_state_payloads_round_trip() {
        assert_exact_codec(&TakeControlRequest {});
        assert_exact_codec(&TakeControlResponse {
            granted: false,
            owner_id: "o".repeat(MAX_CONTROL_OWNER_ID_BYTES),
        });
        assert_exact_codec(&ReleaseControlRequest {});
        assert_exact_codec(&ReleaseControlResponse { released: true });
        assert_exact_codec(&ControlOwnerChanged {
            owner_id: String::new(),
            is_you: false,
        });
        for path in [StreamPath::Direct, StreamPath::Relay] {
            assert_exact_codec(&StreamStateUpdate {
                path,
                reason: "r".repeat(MAX_STREAM_STATE_REASON_BYTES),
            });
        }
    }

    #[test]
    fn control_messages_carry_their_payload_behind_its_tag() {
        // A request and its response share a tag; only the request has an empty body.
        let messages = [
            (
                44,
                ControlMessage::TakeControlRequest(TakeControlRequest {}),
            ),
            (
                44,
                ControlMessage::TakeControlResponse(TakeControlResponse {
                    granted: false,
                    owner_id: String::new(),
                }),
            ),
            (
                45,
                ControlMessage::ReleaseControlRequest(ReleaseControlRequest {}),
            ),
            (
                45,
                ControlMessage::ReleaseControlResponse(ReleaseControlResponse { released: false }),
            ),
            (
                46,
                ControlMessage::ControlOwnerChanged(ControlOwnerChanged {
                    owner_id: "viewer-1".into(),
                    is_you: true,
                }),
            ),
            (
                47,
                ControlMessage::StreamState(StreamStateUpdate {
                    path: StreamPath::Relay,
                    reason: "no direct path".into(),
                }),
            ),
        ];
        for (tag, message) in messages {
            let message_type = ControlMessageType::try_from(tag).unwrap();
            assert_eq!(ControlMessageType::ALL[tag as usize], message_type);
            assert_eq!(message.message_type(), message_type);
            let wire = message.encode().unwrap();
            assert_eq!(wire[0], tag);
            assert_eq!(ControlMessage::decode(&wire).unwrap(), message);
        }
    }

    #[test]
    fn stream_state_reason_is_bounded_and_big_endian() {
        let mut update = StreamStateUpdate {
            path: StreamPath::Relay,
            reason: "r".repeat(MAX_STREAM_STATE_REASON_BYTES),
        };
        assert_eq!(update.encode().unwrap()[..4], [1, 1, 0, b'r']);
        update.reason.push('r');
        let error = CodecError::LengthLimit {
            field: "stream state reason",
            actual: MAX_STREAM_STATE_REASON_BYTES + 1,
            max: MAX_STREAM_STATE_REASON_BYTES,
        };
        assert_eq!(update.encode().unwrap_err(), error);
        assert_eq!(StreamStateUpdate::decode(&[1, 1, 1]).unwrap_err(), error);
    }

    #[test]
    fn unknown_stream_path_is_an_invalid_tag() {
        let error = CodecError::InvalidTag {
            field: "stream path",
            value: 2,
        };
        assert_eq!(StreamPath::from_u8(2).unwrap_err(), error);
        assert_eq!(StreamStateUpdate::decode(&[2, 0, 0]).unwrap_err(), error);
    }
}
