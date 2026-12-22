// Temporary measurement: what each latency option costs.
use ferryx_rd_render::{AudioQueue, VoiceProcessor, MIC_FRAME_SAMPLES};

#[test]
fn noise_reduction() {
    let queue = AudioQueue::default();
    let mut processor = VoiceProcessor::new(&queue).unwrap();
    let mut seed = 1u64;
    let (mut before, mut after) = (0.0f64, 0.0f64);
    for n in 0..1_000 {
        let mut frame: [f32; MIC_FRAME_SAMPLES] = std::array::from_fn(|_| {
            seed = seed * 48_271 % 2_147_483_647;
            0.02 * (seed as f32 / 1_073_741_823.5 - 1.0)
        });
        let input: f64 = frame.iter().map(|s| f64::from(*s).powi(2)).sum();
        processor.process(&mut frame).unwrap();
        if n >= 500 {
            before += input;
            after += frame.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>();
        }
    }
    println!("COST stationary_noise_reduction_db={:.1}", 10.0 * (before / after.max(1e-20)).log10());
}

