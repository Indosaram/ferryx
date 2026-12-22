// Temporary measurement: what Opus low-delay mode changes.
use opus::{Application, Channels, Encoder};

#[test]
fn opus_modes() {
    for (name, application) in [("voip", Application::Voip), ("low_delay", Application::LowDelay)] {
        let mut encoder = Encoder::new(48_000, Channels::Mono, application).unwrap();
        encoder.set_bitrate(opus::Bitrate::Bits(64_000)).unwrap();
        encoder.set_inband_fec(true).unwrap();
        encoder.set_packet_loss_perc(10).unwrap();
        encoder.set_dtx(true).unwrap();
        let packets: Vec<Vec<u8>> = (0..300)
            .map(|frame| {
                let level = if frame < 200 { 0.2 } else { 0.0 };
                let pcm: [f32; 480] = std::array::from_fn(|i| {
                    let t = (frame * 480 + i) as f32 / 48_000.0;
                    level * (std::f32::consts::TAU * 300.0 * t).sin()
                });
                encoder.encode_vec_float(&pcm, 400).unwrap()
            })
            .collect();
        // Only SILK and hybrid packets (TOC config below 16) can carry in-band FEC.
        let config = packets[100][0] >> 3;
        let silent = &packets[240..];
        println!(
            "COST opus {name} lookahead_samples={} toc_config={config} silence_bytes_mean={}",
            encoder.get_lookahead().unwrap(),
            silent.iter().map(Vec::len).sum::<usize>() / silent.len()
        );
    }
}
