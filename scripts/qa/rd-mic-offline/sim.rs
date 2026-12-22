// Temporary measurement: what the jitter target's rounding costs and saves.
use ferryx_rd_voice::{FrameKind, VoiceDecoder, FRAME_SAMPLES, MAX_OPUS_BYTES, SAMPLE_RATE};

const FRAMES: usize = 6_000;

#[test]
fn rounding_trade_off() {
    let mut encoder = opus::Encoder::new(SAMPLE_RATE, opus::Channels::Mono, opus::Application::Voip).unwrap();
    encoder.set_inband_fec(true).unwrap();
    encoder.set_packet_loss_perc(10).unwrap();
    println!("ENCODER lookahead_samples={}", encoder.get_lookahead().unwrap());
    let packets: Vec<Vec<u8>> = (0..FRAMES)
        .map(|frame| {
            let pcm: [f32; FRAME_SAMPLES] = std::array::from_fn(|i| {
                let t = (frame * FRAME_SAMPLES + i) as f32 / SAMPLE_RATE as f32;
                let level = if frame % 150 < 100 { 0.2 } else { 0.0 };
                level * (std::f32::consts::TAU * 300.0 * t).sin()
            });
            encoder.encode_vec_float(&pcm, MAX_OPUS_BYTES).unwrap()
        })
        .collect();
    for (name, jitter_us, loss_percent) in
        [("clean_1ms", 1_000, 0), ("capture_burst_6ms", 6_000, 0), ("jitter_12ms", 12_000, 0), ("impaired_30ms_5pct", 30_000, 5)]
    {
        for phase_us in [1_000u64, 3_000, 5_000, 7_000, 9_000] {
            let mut seed = 7u64;
            let mut random = move |below: u64| {
                seed = seed * 48_271 % 2_147_483_647;
                seed % below.max(1)
            };
            let mut arrivals: Vec<(u64, usize)> = (0..FRAMES)
                .filter_map(|seq| {
                    let at = seq as u64 * 10_000 + random(jitter_us);
                    (random(100) >= loss_percent).then_some((at, seq))
                })
                .collect();
            arrivals.sort_unstable();
            let sent = arrivals.clone();
            let mut decoder = VoiceDecoder::new().unwrap();
            let (mut next, mut plc, mut expand, mut silence, mut fec) = (0, 0, 0, 0, 0);
            let mut dwell = Vec::new();
            for tick in 0..FRAMES as u64 {
                let now = tick * 10_000 + phase_us;
                while next < sent.len() && sent[next].0 <= now {
                    let (at, seq) = sent[next];
                    decoder.push(seq as u32, 0, 0, packets[seq].clone(), at);
                    next += 1;
                }
                decoder.pull_10ms();
                let stats = decoder.stats();
                // The first second is the initial fill, not the steady state.
                if tick < 100 {
                    continue;
                }
                match stats.last_pull {
                    FrameKind::Plc => plc += 1,
                    FrameKind::Expand => expand += 1,
                    FrameKind::Silence => silence += 1,
                    FrameKind::Fec => fec += 1,
                    FrameKind::Decoded => {
                        let seq = stats.last_pull_seq.unwrap() as usize;
                        dwell.push(now.saturating_sub(seq as u64 * 10_000));
                    }
                }
            }
            dwell.sort_unstable();
            println!(
                "SIM {name} phase={phase_us} delay_p50={} delay_p95={} plc={plc} expand={expand} silence={silence} fec={fec}",
                dwell[dwell.len() / 2],
                dwell[dwell.len() * 95 / 100],
            );
        }
    }
}
