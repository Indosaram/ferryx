//! Opus voice codec for the remote-desktop microphone uplink.
//!
//! The viewer encodes 10 ms mono frames with [`VoiceEncoder`] and sends every
//! [`EncodedTick`] that carries a packet. The host feeds each received frame to
//! a [`VoiceDecoder`] and pulls exactly one 10 ms frame per playout tick; the
//! decoder's jitter buffer, FEC and concealment turn an irregular, lossy packet
//! stream into continuous audio.
//!
//! The crate is codec and buffering only: no audio devices, threads or clocks.
//! Callers pass every timestamp in microseconds, and the wire fields of a
//! `MicFrame` (`frame_seq`, `flags`, `capture_us`) as plain integers.

mod decoder;
mod encoder;
mod jitter;

pub use decoder::{FrameKind, PushOutcome, VoiceDecoder, VoiceStats};
pub use encoder::{EncodedTick, VoiceEncoder, ENCODER_LOOKAHEAD};
pub use opus::Error;

/// Sample rate of every PCM frame in and out of this crate.
pub const SAMPLE_RATE: u32 = 48_000;
/// Samples in one 10 ms mono frame.
pub const FRAME_SAMPLES: usize = 480;
/// Duration of one frame in microseconds.
pub const FRAME_US: u64 = 10_000;
/// `flags` bit set on the first packet of a talkspurt.
///
/// Mirrors `ferryx_rd_proto::MIC_FLAG_TALKSPURT_START`; this crate takes the
/// wire fields as plain integers and does not depend on the protocol crate.
pub const MIC_FLAG_TALKSPURT_START: u8 = 1;
/// Largest Opus payload one frame may carry.
///
/// Mirrors `ferryx_rd_proto::MAX_MIC_OPUS_BYTES`.
pub const MAX_OPUS_BYTES: usize = 400;
