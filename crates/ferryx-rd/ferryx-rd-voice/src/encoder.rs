//! Viewer side: one Opus packet per 10 ms capture tick.
use std::time::Duration;

use opus::{Application, Bitrate, Channels, Encoder};

use crate::{FRAME_SAMPLES, MAX_OPUS_BYTES, MIC_FLAG_TALKSPURT_START, SAMPLE_RATE};

/// libopus marks a DTX frame with a packet this short (the TOC byte alone):
/// there is nothing worth sending.
const DTX_MAX_BYTES: usize = 2;

/// The result of one 10 ms capture tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedTick {
    /// Advances by one every tick, including the ticks DTX suppressed, so the
    /// receiver can tell a DTX pause from loss.
    pub frame_seq: u32,
    /// [`MIC_FLAG_TALKSPURT_START`] on the first packet of the stream and on
    /// the first packet after a suppressed tick, 0 otherwise.
    pub flags: u8,
    /// The packet to send, or `None` when DTX suppressed this tick.
    pub opus: Option<Vec<u8>>,
}

/// How far the encoder's lookahead shifts the decoded audio later (312 samples at 48 kHz).
pub const ENCODER_LOOKAHEAD: Duration = Duration::from_micros(6_500);

/// Mono 48 kHz VoIP Opus encoder: 10 ms frames, 64 kb/s, in-band FEC tuned
/// for 10 % loss, DTX on.
pub struct VoiceEncoder {
    encoder: Encoder,
    next_seq: u32,
    /// No packet went out on the previous tick (or no tick has run yet).
    after_gap: bool,
}

impl VoiceEncoder {
    pub fn new() -> Result<Self, opus::Error> {
        let mut encoder = Encoder::new(SAMPLE_RATE, Channels::Mono, Application::Voip)?;
        encoder.set_bitrate(Bitrate::Bits(64_000))?;
        encoder.set_inband_fec(true)?;
        encoder.set_packet_loss_perc(10)?;
        encoder.set_dtx(true)?;
        Ok(Self {
            encoder,
            next_seq: 0,
            after_gap: true,
        })
    }

    /// Starts a new talkspurt with the next packet, for a capture that paused
    /// (the microphone closed and reopened). Ticks that never ran are not
    /// counted, so `frame_seq` stays contiguous across the pause.
    pub fn mark_gap(&mut self) {
        self.after_gap = true;
    }

    /// Counts a tick that produced nothing to encode (its audio could not be
    /// processed): `frame_seq` advances past it and the next packet starts a
    /// new talkspurt, so the receiver plays the skipped tick as a DTX pause:
    /// silence, not counted as loss.
    pub fn skip_tick(&mut self) {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.after_gap = true;
    }

    /// Encodes one tick. `frame_seq` advances even when this returns an error:
    /// the tick happened, nothing was sent for it, and the next packet starts a
    /// new talkspurt.
    pub fn encode_10ms(&mut self, pcm: &[f32; FRAME_SAMPLES]) -> Result<EncodedTick, opus::Error> {
        let frame_seq = self.next_seq;
        self.next_seq = frame_seq.wrapping_add(1);
        let mut packet = [0u8; MAX_OPUS_BYTES];
        let len = match self.encoder.encode_float(pcm, &mut packet) {
            Ok(len) => len,
            Err(error) => {
                self.after_gap = true;
                return Err(error);
            }
        };
        if len <= DTX_MAX_BYTES {
            self.after_gap = true;
            return Ok(EncodedTick {
                frame_seq,
                flags: 0,
                opus: None,
            });
        }
        let flags = if self.after_gap {
            MIC_FLAG_TALKSPURT_START
        } else {
            0
        };
        self.after_gap = false;
        Ok(EncodedTick {
            frame_seq,
            flags,
            opus: Some(packet[..len].to_vec()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frame: usize) -> [f32; FRAME_SAMPLES] {
        std::array::from_fn(|i| {
            let n = (frame * FRAME_SAMPLES + i) as f32;
            (n * 300.0 * std::f32::consts::TAU / SAMPLE_RATE as f32).sin() * 0.2
        })
    }

    #[test]
    fn lookahead_is_the_published_delay() {
        let mut encoder = VoiceEncoder::new().unwrap();
        let samples = encoder.encoder.get_lookahead().unwrap();
        assert_eq!(
            Duration::from_micros(samples as u64 * 1_000_000 / u64::from(SAMPLE_RATE)),
            ENCODER_LOOKAHEAD
        );
    }

    #[test]
    fn frame_seq_counts_every_tick_and_talkspurts_are_flagged() {
        let mut encoder = VoiceEncoder::new().unwrap();
        let mut ticks = Vec::new();
        for frame in 0..50 {
            ticks.push(encoder.encode_10ms(&tone(frame)).unwrap());
        }
        for _ in 0..60 {
            ticks.push(encoder.encode_10ms(&[0.0; FRAME_SAMPLES]).unwrap());
        }
        for frame in 0..50 {
            ticks.push(encoder.encode_10ms(&tone(frame)).unwrap());
        }

        for (i, tick) in ticks.iter().enumerate() {
            assert_eq!(tick.frame_seq, i as u32);
            if let Some(packet) = &tick.opus {
                assert!(packet.len() > DTX_MAX_BYTES && packet.len() <= MAX_OPUS_BYTES);
            }
        }
        assert!(ticks[..10].iter().all(|tick| tick.opus.is_some()));
        assert!(
            ticks[50..110].iter().any(|tick| tick.opus.is_none()),
            "DTX never engaged on silence"
        );
        assert_eq!(ticks[0].flags, MIC_FLAG_TALKSPURT_START);
        for pair in ticks.windows(2) {
            if pair[1].opus.is_some() {
                let expected = if pair[0].opus.is_none() {
                    MIC_FLAG_TALKSPURT_START
                } else {
                    0
                };
                assert_eq!(pair[1].flags, expected, "tick {}", pair[1].frame_seq);
            } else {
                assert_eq!(pair[1].flags, 0);
            }
        }
    }

    #[test]
    fn a_marked_gap_starts_a_new_talkspurt_without_skipping_frame_seq() {
        let mut encoder = VoiceEncoder::new().unwrap();
        let first = encoder.encode_10ms(&tone(0)).unwrap();
        let second = encoder.encode_10ms(&tone(1)).unwrap();
        assert_eq!(second.flags, 0);
        encoder.mark_gap();
        let resumed = encoder.encode_10ms(&tone(2)).unwrap();
        assert_eq!(first.flags, MIC_FLAG_TALKSPURT_START);
        assert_eq!(resumed.flags, MIC_FLAG_TALKSPURT_START);
        assert_eq!(resumed.frame_seq, second.frame_seq + 1);
    }

    #[test]
    fn a_skipped_tick_advances_frame_seq_and_starts_a_new_talkspurt() {
        let mut encoder = VoiceEncoder::new().unwrap();
        let first = encoder.encode_10ms(&tone(0)).unwrap();
        encoder.skip_tick();
        let resumed = encoder.encode_10ms(&tone(2)).unwrap();
        assert_eq!(resumed.frame_seq, first.frame_seq + 2);
        assert_eq!(resumed.flags, MIC_FLAG_TALKSPURT_START);
    }

    #[test]
    fn frame_seq_wraps() {
        let mut encoder = VoiceEncoder::new().unwrap();
        encoder.next_seq = u32::MAX;
        assert_eq!(encoder.encode_10ms(&tone(0)).unwrap().frame_seq, u32::MAX);
        assert_eq!(encoder.encode_10ms(&tone(1)).unwrap().frame_seq, 0);
    }
}
