//! Shared host audio framing: 48kHz stereo, 10ms restricted-lowdelay Opus.
use opus::{Application, Bitrate, Channels, Encoder};

/// Interleaved stereo samples in one 10 ms 48 kHz Opus block (480 frames × 2 channels).
pub const OPUS_FRAME_SAMPLES: usize = 960;
/// Valid RFC 6716 10 ms 48 kHz stereo CELT silence frame (`config=30, stereo=1, code=0`).
pub const OPUS_SILENCE_FRAME: [u8; 3] = [0xf4, 0xff, 0xfe];
/// Maximum encoded Opus packet bytes for one 10 ms frame.
const MAX_OPUS_PACKET_BYTES: usize = 1275;
/// Consecutive all-zero 10 ms blocks encoded through `libopus` after non-zero audio
/// before switching to [`OPUS_SILENCE_FRAME`], letting the encoder filter tail settle.
const SILENCE_HANGOVER_BLOCKS: u8 = 4;

pub struct AudioOpusEncoder {
    encoder: Encoder,
    pending: Vec<f32>,
    packet_scratch: [u8; MAX_OPUS_PACKET_BYTES],
    silent_blocks: u8,
}

#[inline]
fn is_exact_silence(samples: &[f32]) -> bool {
    samples.iter().all(|&sample| sample == 0.0)
}

impl AudioOpusEncoder {
    pub fn new() -> Result<Self, opus::Error> {
        let mut encoder = Encoder::new(48_000, Channels::Stereo, Application::LowDelay)?;
        encoder.set_bitrate(Bitrate::Bits(160_000))?;
        Ok(Self {
            encoder,
            pending: Vec::with_capacity(OPUS_FRAME_SAMPLES),
            packet_scratch: [0; MAX_OPUS_PACKET_BYTES],
            // Fresh encoder state is already silent; idle desktops skip encode immediately.
            silent_blocks: SILENCE_HANGOVER_BLOCKS,
        })
    }

    pub fn buffered_frames(&self) -> usize {
        self.pending.len() / 2
    }

    /// Encodes every complete 10 ms stereo block in `pcm` (interleaved little-endian f32),
    /// invoking `on_packet` with each encoded Opus slice without heap allocation.
    ///
    /// Exact-silence blocks (after [`SILENCE_HANGOVER_BLOCKS`] trailing silent blocks following
    /// non-zero audio) bypass `libopus` and emit [`OPUS_SILENCE_FRAME`].
    pub fn encode_pcm_into<E, F>(
        &mut self,
        pcm: &[u8],
        mut on_packet: F,
    ) -> Result<Result<(), E>, opus::Error>
    where
        F: FnMut(&[u8]) -> Result<(), E>,
    {
        for sample in pcm.chunks_exact(4) {
            self.pending
                .push(f32::from_le_bytes(sample.try_into().expect("f32 bytes")));
            if self.pending.len() == OPUS_FRAME_SAMPLES {
                let packet: &[u8] = if is_exact_silence(&self.pending) {
                    if self.silent_blocks >= SILENCE_HANGOVER_BLOCKS {
                        &OPUS_SILENCE_FRAME
                    } else {
                        self.silent_blocks += 1;
                        let len = self
                            .encoder
                            .encode_float(&self.pending, &mut self.packet_scratch)?;
                        &self.packet_scratch[..len]
                    }
                } else {
                    self.silent_blocks = 0;
                    let len = self
                        .encoder
                        .encode_float(&self.pending, &mut self.packet_scratch)?;
                    &self.packet_scratch[..len]
                };
                self.pending.clear();
                if let Err(error) = on_packet(packet) {
                    return Ok(Err(error));
                }
            }
        }
        Ok(Ok(()))
    }

    pub fn encode_pcm(&mut self, pcm: &[u8]) -> Result<Vec<Vec<u8>>, opus::Error> {
        let mut packets = Vec::new();
        let _ = self.encode_pcm_into(pcm, |packet| -> Result<(), std::convert::Infallible> {
            packets.push(packet.to_vec());
            Ok(())
        })?;
        Ok(packets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn arbitrary_capture_blocks_form_exact_ten_ms_packets() {
        let mut encoder = AudioOpusEncoder::new().unwrap();
        assert!(encoder.encode_pcm(&[0; 100 * 8]).unwrap().is_empty());
        assert_eq!(encoder.encode_pcm(&[0; 860 * 8]).unwrap().len(), 2);
        assert!(encoder.pending.is_empty());
    }

    #[test]
    fn round_trip_sine_matches_after_codec_lookahead() {
        let mut encoder = AudioOpusEncoder::new().unwrap();
        let delay = encoder.encoder.get_lookahead().unwrap() as usize;
        let mut decoder = opus::Decoder::new(48_000, Channels::Stereo).unwrap();
        let input: Vec<f32> = (0..480 * 20)
            .flat_map(|i| {
                let value = (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.3;
                [value, value]
            })
            .collect();
        let bytes: Vec<u8> = input.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut decoded = Vec::new();
        for packet in encoder.encode_pcm(&bytes).unwrap() {
            let mut samples = [0.0; 960];
            assert_eq!(
                decoder.decode_float(&packet, &mut samples, false).unwrap(),
                480
            );
            decoded.extend_from_slice(&samples);
        }
        let compared = decoded.len() - delay * 2;
        let mse = input[..compared]
            .iter()
            .zip(&decoded[delay * 2..])
            .map(|(a, b)| (a - b).powi(2))
            .sum::<f32>()
            / compared as f32;
        assert!(mse < 0.002, "round-trip MSE {mse}");
    }

    #[test]
    fn idle_silence_emits_static_celt_silence_frame_and_decodes_cleanly() {
        let mut encoder = AudioOpusEncoder::new().unwrap();
        let mut decoder = opus::Decoder::new(48_000, Channels::Stereo).unwrap();
        let silent_block = vec![0_u8; OPUS_FRAME_SAMPLES * 4];
        let mut count = 0usize;
        encoder
            .encode_pcm_into(&silent_block, |packet| -> Result<(), ()> {
                assert_eq!(packet, &OPUS_SILENCE_FRAME);
                let mut decoded = [1.0_f32; OPUS_FRAME_SAMPLES];
                assert_eq!(
                    decoder.decode_float(packet, &mut decoded, false).unwrap(),
                    480
                );
                assert!(decoded.iter().all(|&s| s.abs() < 1e-4));
                count += 1;
                Ok(())
            })
            .unwrap()
            .unwrap();
        assert_eq!(count, 1);

        // Negative zero (-0.0_f32) must also hit the silence fast-path.
        let mut neg_zero_block = Vec::with_capacity(OPUS_FRAME_SAMPLES * 4);
        for _ in 0..OPUS_FRAME_SAMPLES {
            neg_zero_block.extend_from_slice(&(-0.0_f32).to_le_bytes());
        }
        let packets = encoder.encode_pcm(&neg_zero_block).unwrap();
        assert_eq!(packets, vec![OPUS_SILENCE_FRAME.to_vec()]);
    }

    #[test]
    fn tone_to_silence_runs_hangover_then_switches_to_static_silence_and_recovers() {
        let mut encoder = AudioOpusEncoder::new().unwrap();
        let mut decoder = opus::Decoder::new(48_000, Channels::Stereo).unwrap();
        let tone_block: Vec<u8> = (0..480)
            .flat_map(|i| {
                let s = (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.25;
                [s, s]
            })
            .flat_map(f32::to_le_bytes)
            .collect();
        let silent_block = vec![0_u8; OPUS_FRAME_SAMPLES * 4];

        // Non-zero tone resets hangover and encodes real Opus audio.
        let tone_packets = encoder.encode_pcm(&tone_block).unwrap();
        assert_eq!(tone_packets.len(), 1);
        assert_ne!(tone_packets[0].as_slice(), &OPUS_SILENCE_FRAME);

        // Trailing silent blocks run through libopus during the hangover window.
        for _ in 0..SILENCE_HANGOVER_BLOCKS {
            let packets = encoder.encode_pcm(&silent_block).unwrap();
            assert_eq!(packets.len(), 1);
            let mut decoded = [0.0_f32; OPUS_FRAME_SAMPLES];
            assert_eq!(
                decoder
                    .decode_float(&packets[0], &mut decoded, false)
                    .unwrap(),
                480
            );
        }

        // After hangover, exact silence switches to the 3-byte static CELT silence frame.
        let post_hangover = encoder.encode_pcm(&silent_block).unwrap();
        assert_eq!(post_hangover, vec![OPUS_SILENCE_FRAME.to_vec()]);

        // Resuming audio immediately exits silence fast-path.
        let resumed = encoder.encode_pcm(&tone_block).unwrap();
        assert_eq!(resumed.len(), 1);
        assert_ne!(resumed[0].as_slice(), &OPUS_SILENCE_FRAME);
    }

    #[test]
    fn encode_pcm_into_propagates_callback_error_and_ignores_trailing_partial_bytes() {
        let mut encoder = AudioOpusEncoder::new().unwrap();
        // 2 full blocks + 3 stray trailing bytes (not a multiple of 4).
        let mut pcm = vec![0_u8; OPUS_FRAME_SAMPLES * 4 * 2 + 3];
        pcm[0..4].copy_from_slice(&0.1_f32.to_le_bytes());
        let mut seen = 0usize;
        let result = encoder
            .encode_pcm_into(&pcm, |_| -> Result<(), &'static str> {
                seen += 1;
                Err("downstream backpressure")
            })
            .unwrap();
        assert_eq!(result, Err("downstream backpressure"));
        assert_eq!(seen, 1);
        assert!(encoder.pending.is_empty());
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_audio_opus_silence_fast_path_and_zero_alloc() {
        const BLOCKS: usize = 10_000; // 100 seconds of 10 ms desktop audio
        let silent_block = vec![0_u8; OPUS_FRAME_SAMPLES * 4];
        let mut encoder = AudioOpusEncoder::new().unwrap();
        let mut total_bytes = 0usize;
        let start = Instant::now();
        for _ in 0..BLOCKS {
            encoder
                .encode_pcm_into(&silent_block, |packet| -> Result<(), ()> {
                    total_bytes += packet.len();
                    Ok(())
                })
                .unwrap()
                .unwrap();
        }
        let elapsed = start.elapsed();
        assert_eq!(total_bytes, BLOCKS * OPUS_SILENCE_FRAME.len());
        println!(
            "10WH_BENCH audio_opus_silence_fast_path blocks={} total_bytes={} elapsed_ms={:.3}",
            BLOCKS,
            total_bytes,
            elapsed.as_secs_f64() * 1000.0
        );
    }
}
