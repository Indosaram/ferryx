//! 10ms stereo Opus decoder and packet-loss concealment.
pub struct AudioOpusDecoder {
    decoder: opus::Decoder,
    samples: [f32; 960],
}

impl AudioOpusDecoder {
    pub fn new() -> Result<Self, opus::Error> {
        Ok(Self {
            decoder: opus::Decoder::new(48_000, opus::Channels::Stereo)?,
            samples: [0.0; 960],
        })
    }
    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<u8>, opus::Error> {
        let frames = self
            .decoder
            .decode_float(packet, &mut self.samples, false)?;
        let sample_count = frames * 2;
        let mut out = Vec::with_capacity(sample_count * std::mem::size_of::<f32>());
        for &sample in &self.samples[..sample_count] {
            out.extend_from_slice(&sample.to_le_bytes());
        }
        Ok(out)
    }
    pub fn conceal(&mut self) -> Result<Vec<u8>, opus::Error> {
        // Empty input invokes libopus PLC. Restricted-lowdelay CELT has no SILK FEC.
        self.decode(&[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plc_on_gap_produces_exact_ten_ms_of_finite_stereo_pcm() {
        let mut encoder =
            opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::LowDelay)
                .unwrap();
        let mut packet = [0; 1275];
        let size = encoder.encode_float(&[0.1; 960], &mut packet).unwrap();
        let mut decoder = AudioOpusDecoder::new().unwrap();
        assert_eq!(decoder.decode(&packet[..size]).unwrap().len(), 3840);
        let concealed = decoder.conceal().unwrap();
        assert_eq!(concealed.len(), 3840);
        assert!(concealed
            .chunks_exact(4)
            .all(|s| f32::from_le_bytes(s.try_into().unwrap()).is_finite()));
        assert_eq!(decoder.decode(&packet[..size]).unwrap().len(), 3840);
    }

    #[test]
    fn decode_matches_le_bytes_with_exact_capacity() {
        let mut encoder =
            opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::LowDelay)
                .unwrap();
        let mut input = [0.0f32; 960];
        for (i, sample) in input.iter_mut().enumerate() {
            *sample = ((i as f32) * 0.03).sin() * 0.5;
        }
        let mut packet = [0u8; 1275];
        let size = encoder.encode_float(&input, &mut packet).unwrap();
        let mut decoder = AudioOpusDecoder::new().unwrap();
        let pcm = decoder.decode(&packet[..size]).unwrap();
        assert_eq!(pcm.len(), 3840);
        assert_eq!(pcm.capacity(), 3840);
        let expected: Vec<u8> = decoder.samples[..960]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        assert_eq!(pcm, expected);
    }

    #[test]
    fn decode_rejects_corrupt_packet_and_recovers_with_plc() {
        let mut encoder =
            opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::LowDelay)
                .unwrap();
        let mut packet = [0u8; 1275];
        let size = encoder.encode_float(&[0.2; 960], &mut packet).unwrap();
        let mut decoder = AudioOpusDecoder::new().unwrap();
        assert_eq!(decoder.decode(&packet[..size]).unwrap().len(), 3840);

        // Corrupt TOC / truncated frame should return an Opus error without panicking.
        let corrupt = [0xFFu8; 3];
        assert!(decoder.decode(&corrupt).is_err());

        // Subsequent PLC and valid packet must still produce finite 10ms stereo PCM.
        let concealed = decoder.conceal().unwrap();
        assert_eq!(concealed.len(), 3840);
        assert!(concealed
            .chunks_exact(4)
            .all(|b| f32::from_le_bytes(b.try_into().unwrap()).is_finite()));
        assert_eq!(decoder.decode(&packet[..size]).unwrap().len(), 3840);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_audio_opus_decode() {
        const ITERS: usize = 20_000;
        let mut encoder =
            opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::LowDelay)
                .unwrap();
        let mut input = [0.0f32; 960];
        for (i, sample) in input.iter_mut().enumerate() {
            *sample = ((i as f32) * 0.05).sin() * 0.4;
        }
        let mut packet = [0u8; 1275];
        let size = encoder.encode_float(&input, &mut packet).unwrap();
        let mut decoder = AudioOpusDecoder::new().unwrap();
        let mut total_bytes = 0usize;
        let started = std::time::Instant::now();
        for _ in 0..ITERS {
            let pcm = decoder.decode(&packet[..size]).unwrap();
            total_bytes += pcm.len();
        }
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        println!(
            "10WH_BENCH ferryx-rd-decode audio_opus_decode iters={ITERS} total_bytes={total_bytes} elapsed_ms={elapsed_ms:.2}"
        );
    }
}
