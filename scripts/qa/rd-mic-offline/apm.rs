// Temporary measurement: how many samples voice processing delays the microphone.
use ferryx_rd_render::{AudioQueue, VoiceProcessor, MIC_FRAME_SAMPLES};

#[test]
fn processing_delay() {
    let queue = AudioQueue::default();
    let mut processor = VoiceProcessor::new(&queue).unwrap();
    let mut seed = 1u64;
    let input: Vec<f32> = (0..48_000 * 6)
        .map(|i| {
            seed = seed * 48_271 % 2_147_483_647;
            let envelope = 0.5 + 0.5 * (std::f32::consts::TAU * 4.0 * i as f32 / 48_000.0).sin();
            0.2 * envelope * (seed as f32 / 1_073_741_823.5 - 1.0)
        })
        .collect();
    let mut output = Vec::with_capacity(input.len());
    for chunk in input.chunks_exact(MIC_FRAME_SAMPLES) {
        let mut frame = [0.0; MIC_FRAME_SAMPLES];
        frame.copy_from_slice(chunk);
        processor.process(&mut frame).unwrap();
        output.extend_from_slice(&frame);
    }
    let (from, to) = (48_000 * 3, 48_000 * 5);
    let score = |lag: usize| -> f32 {
        let (mut dot, mut a, mut b) = (0.0, 0.0, 0.0);
        for i in from..to {
            dot += input[i] * output[i + lag];
            a += input[i] * input[i];
            b += output[i + lag] * output[i + lag];
        }
        dot / (a * b).sqrt().max(1e-9)
    };
    let (lag, best) = (0..2_000).map(|lag| (lag, score(lag))).max_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
    println!("APM delay_samples={lag} delay_ms={:.2} correlation={best:.2}", lag as f64 / 48.0);
}
