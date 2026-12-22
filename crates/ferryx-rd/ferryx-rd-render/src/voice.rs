//! Microphone voice processing: WebRTC AEC3 echo cancellation, noise suppression, adaptive
//! digital gain and a high-pass filter. The echo canceller's far-end reference is the playback
//! tap of [`AudioQueue`]: exactly what the output device played, after volume and mute, so host
//! audio coming out of the viewer's speakers is not sent back to the host.

use std::time::Duration;

use webrtc_audio_processing::config::{
    AdaptiveDigital, EchoCanceller, GainController, GainController2, HighPassFilter,
    NoiseSuppression, NoiseSuppressionLevel,
};
use webrtc_audio_processing::{Config, Processor};

use crate::{
    AudioError, AudioQueue, FarEndTap, MonoTo48k, TapRead, AUDIO_SAMPLE_RATE, MIC_FRAME_SAMPLES,
};

/// The delay hint is re-sent only when it moves by at least one AEC3 block.
const DELAY_HINT_STEP_MS: u16 = 4;

/// AEC3 refreshes its ERLE metric once per 10 s of reference
/// (`kMetricsReportingIntervalBlocks`) and reports a placeholder before that.
const AEC_METRICS_INTERVAL_FRAMES: u64 = 1_000;

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct VoiceStats {
    /// 10 ms microphone frames processed.
    pub capture_frames: u64,
    /// 10 ms far-end frames handed to the echo canceller.
    pub reference_frames: u64,
    /// Output streams that fed the tap; each one after the first (an output
    /// device switch) reset the echo canceller.
    pub playback_streams: u64,
    /// Played samples the tap lost because processing fell behind playback.
    pub reference_dropped_samples: u64,
    /// Times the reference was realigned after such a loss.
    pub reference_gaps: u64,
    /// Delay hint currently given to AEC3 (playback + capture latency).
    pub stream_delay_ms: Option<u16>,
    /// AEC3's ERLE estimate; `None` until AEC3 has reported one, which it
    /// does once per 10 s of reference.
    pub echo_return_loss_enhancement_db: Option<f64>,
    /// AEC3's render delay estimate; `None` while no reference has been fed.
    pub echo_delay_ms: Option<u32>,
}

/// How far [`VoiceProcessor::process`] shifts the audio later: the filter banks of echo
/// cancellation and noise suppression. No timestamp on a frame shows it.
pub const VOICE_PROCESSING_DELAY: Duration = Duration::from_micros(10_958);

/// Cleans 48 kHz mono microphone frames. Runs on a capture worker thread,
/// never inside a device callback.
pub struct VoiceProcessor {
    processor: Processor,
    config: Config,
    tap: FarEndTap,
    /// Device-rate far-end samples read from the tap.
    played: Vec<f32>,
    /// Converter for the output stream currently feeding the tap.
    reference: Option<MonoTo48k>,
    /// 48 kHz far-end samples short of a whole frame.
    render: Vec<f32>,
    capture_latency: Option<Duration>,
    /// Output rate of the stream feeding the reference.
    reference_rate: u32,
    /// Reference frames AEC3 has seen since it was last reset.
    aec_reference_frames: u64,
    stats: VoiceStats,
}

impl VoiceProcessor {
    /// Process against whatever `playback` plays: the renderer of that queue,
    /// on any output device, feeds the echo canceller's reference.
    pub fn new(playback: &AudioQueue) -> Result<Self, AudioError> {
        Self::with_config(playback, voice_config())
    }

    fn with_config(playback: &AudioQueue, config: Config) -> Result<Self, AudioError> {
        let processor = Processor::new(AUDIO_SAMPLE_RATE).map_err(voice_error)?;
        processor.set_config(config);
        Ok(Self {
            processor,
            config,
            tap: playback.attach_far_end_tap(),
            played: Vec::with_capacity(MIC_FRAME_SAMPLES * 4),
            reference: None,
            render: Vec::with_capacity(MIC_FRAME_SAMPLES * 4),
            capture_latency: None,
            reference_rate: 0,
            aec_reference_frames: 0,
            stats: VoiceStats::default(),
        })
    }

    /// The microphone's capture-to-callback latency
    /// ([`crate::AudioInputStatus::capture_latency_us`]); with the output's
    /// playback latency it forms the echo canceller's delay hint.
    pub fn set_capture_latency(&mut self, latency: Option<Duration>) {
        self.capture_latency = latency;
    }

    /// Clean one microphone frame in place. Never waits for far-end audio: a
    /// silent or missing reference just leaves the near end as it is.
    pub fn process(&mut self, frame: &mut [f32; MIC_FRAME_SAMPLES]) -> Result<(), AudioError> {
        self.feed_reference()?;
        self.update_delay_hint();
        self.processor
            .process_capture_frame([&mut frame[..]])
            .map_err(voice_error)?;
        self.stats.capture_frames += 1;
        Ok(())
    }

    pub fn stats(&self) -> VoiceStats {
        let aec = self.processor.get_stats();
        let fed = self.aec_reference_frames;
        VoiceStats {
            reference_dropped_samples: self.tap.dropped_samples(),
            echo_return_loss_enhancement_db: aec
                .echo_return_loss_enhancement
                .filter(|_| fed >= AEC_METRICS_INTERVAL_FRAMES),
            echo_delay_ms: aec.delay_ms.filter(|_| fed > 0),
            ..self.stats
        }
    }

    /// Hand every whole frame played since the last call to the echo canceller.
    fn feed_reference(&mut self) -> Result<(), AudioError> {
        loop {
            match self.tap.read(&mut self.played) {
                TapRead::Samples => break,
                TapRead::StreamChanged { sample_rate } => self.start_stream(sample_rate)?,
                TapRead::Gap => self.realign_reference()?,
            }
        }
        if let Some(reference) = &mut self.reference {
            reference.pending.extend_from_slice(&self.played);
            let render = &mut self.render;
            reference.convert(|samples| render.extend_from_slice(samples))?;
        }
        self.played.clear();
        let whole = self.render.len() - self.render.len() % MIC_FRAME_SAMPLES;
        for frame in self.render[..whole].chunks_exact(MIC_FRAME_SAMPLES) {
            self.processor
                .analyze_render_frame([frame])
                .map_err(voice_error)?;
            self.stats.reference_frames += 1;
            self.aec_reference_frames += 1;
        }
        self.render.drain(..whole);
        Ok(())
    }

    fn start_stream(&mut self, sample_rate: u32) -> Result<(), AudioError> {
        if self.stats.playback_streams > 0 {
            // Another output device: new echo path and delay, so the adapted
            // filter and delay estimate no longer apply.
            self.processor.reinitialize();
            self.aec_reference_frames = 0;
        }
        self.stats.playback_streams += 1;
        self.reference_rate = sample_rate;
        self.reference = Some(MonoTo48k::new(sample_rate, MIC_FRAME_SAMPLES * 4)?);
        self.render.clear();
        Ok(())
    }

    /// Drop the partial reference around a tap gap: what follows is current
    /// playback again, and AEC3's delay estimator re-locks on it.
    fn realign_reference(&mut self) -> Result<(), AudioError> {
        self.stats.reference_gaps += 1;
        self.played.clear();
        self.render.clear();
        if self.reference.is_some() {
            self.reference = Some(MonoTo48k::new(self.reference_rate, MIC_FRAME_SAMPLES * 4)?);
        }
        Ok(())
    }

    fn update_delay_hint(&mut self) {
        let playback = self.tap.playback_latency();
        let hint = (playback.is_some() || self.capture_latency.is_some()).then(|| {
            let total = playback.unwrap_or_default() + self.capture_latency.unwrap_or_default();
            u16::try_from(total.as_millis()).unwrap_or(u16::MAX)
        });
        let changed = match (hint, self.stats.stream_delay_ms) {
            (Some(new), Some(old)) => new.abs_diff(old) >= DELAY_HINT_STEP_MS,
            (new, old) => new != old,
        };
        if changed {
            self.stats.stream_delay_ms = hint;
            self.config.echo_canceller = Some(EchoCanceller::Full {
                stream_delay_ms: hint,
            });
            self.processor.set_config(self.config);
        }
    }
}

fn voice_config() -> Config {
    Config {
        echo_canceller: Some(EchoCanceller::Full {
            stream_delay_ms: None,
        }),
        noise_suppression: Some(NoiseSuppression {
            level: NoiseSuppressionLevel::Moderate,
            analyze_linear_aec_output: false,
        }),
        gain_controller: Some(GainController::GainController2(GainController2 {
            input_volume_controller_enabled: false,
            // Unity gain until AGC2 has measured speech: its default 15 dB
            // initial gain lifts residual echo by as much right after the mic
            // opens, before the first word.
            adaptive_digital: Some(AdaptiveDigital {
                initial_gain_db: 0.0,
                ..AdaptiveDigital::default()
            }),
            ..GainController2::default()
        })),
        high_pass_filter: Some(HighPassFilter::default()),
        ..Config::default()
    }
}

fn voice_error(error: webrtc_audio_processing::Error) -> AudioError {
    AudioError::VoiceProcessing(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::f32::consts::PI;
    use std::ops::Range;

    use rubato::{
        Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
    };

    use super::*;
    use crate::AudioRenderer;

    const RATE: usize = AUDIO_SAMPLE_RATE as usize;
    /// Acoustic echo path from the speaker to the microphone: a 40 ms direct
    /// path at -6 dB plus two weaker reflections.
    const ECHO_PATH: [(usize, f32); 3] = [(1_920, 0.5), (2_064, 0.15), (2_256, -0.08)];

    fn at(seconds: f32) -> usize {
        (seconds * RATE as f32) as usize
    }

    #[test]
    fn processing_shifts_the_microphone_by_the_published_delay() {
        let mut processor = VoiceProcessor::new(&AudioQueue::default()).unwrap();
        let mut seed = 1u64;
        let input: Vec<f32> = (0..RATE * 6)
            .map(|i| {
                seed = seed * 48_271 % 2_147_483_647;
                let envelope = 0.5 + 0.5 * (2.0 * PI * 4.0 * i as f32 / RATE as f32).sin();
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
        let score = |lag: usize| -> f32 {
            let (mut dot, mut energy) = (0.0, 1e-9);
            for i in at(3.0)..at(5.0) {
                dot += input[i] * output[i + lag];
                energy += output[i + lag] * output[i + lag];
            }
            dot / energy.sqrt()
        };
        let lag = (0..2_000)
            .max_by(|a, b| score(*a).total_cmp(&score(*b)))
            .unwrap();
        let measured = Duration::from_micros(lag as u64 * 1_000_000 / RATE as u64);
        assert!(
            measured.abs_diff(VOICE_PROCESSING_DELAY) < Duration::from_millis(1),
            "{measured:?}"
        );
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 40) as f32 / (1u64 << 23) as f32 - 1.0
        }
    }

    fn scale_to_rms(mut signal: Vec<f32>, window: Range<usize>, rms: f32) -> Vec<f32> {
        let active = &signal[window];
        let current = (active.iter().map(|s| s * s).sum::<f32>() / active.len() as f32).sqrt();
        signal.iter_mut().for_each(|s| *s *= rms / current);
        signal
    }

    /// A voiced speaker from `start`: 12 harmonics of a gliding pitch,
    /// `syllables` a second with silent gaps between them.
    fn voiced(seconds: f32, (start, end): (f32, f32), pitch: f32, syllables: f32) -> Vec<f32> {
        let mut phase = 0.0f32;
        (0..at(seconds))
            .map(|i| {
                let t = i as f32 / RATE as f32;
                if t < start || t >= end {
                    return 0.0;
                }
                let f0 = pitch * (1.0 + 0.2 * (2.0 * PI * 0.2 * syllables * t).sin());
                phase = (phase + f0 / RATE as f32).fract();
                let harmonics: f32 = (1..=12)
                    .map(|k| (2.0 * PI * k as f32 * phase).sin() / k as f32)
                    .sum();
                let envelope = (2.0 * PI * syllables * (t - start)).sin().max(0.0);
                harmonics * envelope * envelope
            })
            .collect()
    }

    /// Host audio: another voice over broadband noise 20 dB below it, -20 dBFS
    /// RMS. The noise excites every band; the voice keeps noise suppression
    /// from taking credit for the echo canceller's work.
    fn host_audio(seconds: f32) -> Vec<f32> {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let voice = scale_to_rms(
            voiced(seconds, (0.0, seconds), 220.0, 3.0),
            0..at(seconds),
            0.1,
        );
        let signal = voice.iter().map(|v| v + 0.017 * rng.next()).collect();
        scale_to_rms(signal, 0..at(seconds), 0.1)
    }

    /// The viewer talking during `span`, -20 dBFS RMS while talking.
    fn talker(seconds: f32, span: (f32, f32)) -> Vec<f32> {
        let signal = voiced(seconds, span, 140.0, 4.0);
        scale_to_rms(signal, at(span.0)..at(span.1), 0.1)
    }

    /// The shipped chain without the echo canceller: what noise suppression,
    /// AGC2 and the high-pass filter alone make of the talker. With no echo to
    /// remove, AEC must not lower speech below this.
    fn without_aec() -> Config {
        Config {
            echo_canceller: None,
            ..voice_config()
        }
    }

    fn run(
        config: Config,
        seconds: f32,
        speaker_rate: Option<u32>,
        host_muted: bool,
        talk: Option<(f32, f32)>,
    ) -> Room {
        let mut room = Room::new(config, seconds, speaker_rate, host_muted, talk);
        room.run_until(seconds);
        room
    }

    fn level_db(signal: &[f32], from: f32, to: f32) -> f64 {
        let window = &signal[at(from)..at(to)];
        let power = window.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / window.len() as f64;
        10.0 * (power + 1e-20).log10()
    }

    /// One output device: renders the queue at its own rate, and its sound
    /// reaches the 48 kHz microphone through a high-quality resampler.
    struct Speaker {
        renderer: AudioRenderer,
        rate: u32,
        to_mic: Option<SincFixedIn<f32>>,
    }

    impl Speaker {
        fn new(queue: &AudioQueue, rate: u32) -> Self {
            let to_mic = (rate != AUDIO_SAMPLE_RATE).then(|| {
                let parameters = SincInterpolationParameters {
                    sinc_len: 128,
                    f_cutoff: 0.95,
                    interpolation: SincInterpolationType::Cubic,
                    oversampling_factor: 128,
                    window: WindowFunction::BlackmanHarris2,
                };
                SincFixedIn::new(
                    f64::from(AUDIO_SAMPLE_RATE) / f64::from(rate),
                    1.0,
                    parameters,
                    rate as usize / 100,
                    1,
                )
                .expect("acoustic resampler")
            });
            Self {
                renderer: AudioRenderer::new(queue.clone(), rate, 2)
                    .with_target_occupancy_frames(0),
                rate,
                to_mic,
            }
        }

        /// Play 10 ms and append what the microphone hears of it to `air`.
        fn play(&mut self, air: &mut Vec<f32>) {
            let mut device = vec![0.0f32; self.rate as usize / 100 * 2];
            self.renderer.render(&mut device);
            let sound: Vec<f32> = device
                .chunks_exact(2)
                .map(|f| (f[0] + f[1]) * 0.5)
                .collect();
            match &mut self.to_mic {
                None => air.extend_from_slice(&sound),
                Some(resampler) => {
                    let heard = resampler
                        .process(&[sound], None)
                        .expect("acoustic resampling");
                    air.extend_from_slice(&heard[0]);
                }
            }
        }
    }

    /// The viewer's room: host audio plays through `speaker`, the microphone
    /// hears its echo plus the talker, and the processor cleans the capture.
    struct Room {
        queue: AudioQueue,
        voice: VoiceProcessor,
        speaker: Option<Speaker>,
        host: Vec<f32>,
        talker: Vec<f32>,
        air: Vec<f32>,
        capture: Vec<f32>,
        output: Vec<f32>,
        frames: usize,
    }

    impl Room {
        fn new(
            config: Config,
            seconds: f32,
            speaker_rate: Option<u32>,
            host_muted: bool,
            talk: Option<(f32, f32)>,
        ) -> Self {
            let queue = AudioQueue::default();
            queue.set_muted(host_muted).unwrap();
            // 10 ms of lead so a 44.1 kHz renderer never runs dry mid-callback.
            queue
                .push_samples(vec![0.0; MIC_FRAME_SAMPLES * 2])
                .unwrap();
            let voice = VoiceProcessor::with_config(&queue, config).expect("voice processor");
            let speaker = speaker_rate.map(|rate| Speaker::new(&queue, rate));
            let talker = talk.map_or_else(|| vec![0.0; at(seconds)], |span| talker(seconds, span));
            Self {
                queue,
                voice,
                speaker,
                host: host_audio(seconds),
                talker,
                air: Vec::new(),
                capture: Vec::new(),
                output: Vec::new(),
                frames: 0,
            }
        }

        fn run_until(&mut self, seconds: f32) {
            while self.frames * MIC_FRAME_SAMPLES < at(seconds) {
                self.step();
            }
        }

        fn step(&mut self) {
            let start = self.frames * MIC_FRAME_SAMPLES;
            let host = &self.host[start..start + MIC_FRAME_SAMPLES];
            self.queue
                .push_samples(host.iter().flat_map(|&sample| [sample, sample]))
                .unwrap();
            if let Some(speaker) = &mut self.speaker {
                speaker.play(&mut self.air);
            }
            let mut frame = [0.0f32; MIC_FRAME_SAMPLES];
            for (offset, sample) in frame.iter_mut().enumerate() {
                let index = start + offset;
                let echo: f32 = ECHO_PATH
                    .iter()
                    .filter_map(|&(delay, gain)| {
                        let heard = self.air.get(index.checked_sub(delay)?)?;
                        Some(gain * heard)
                    })
                    .sum();
                *sample = echo + self.talker[index];
            }
            self.capture.extend_from_slice(&frame);
            self.voice
                .process(&mut frame)
                .expect("process capture frame");
            self.output.extend_from_slice(&frame);
            self.frames += 1;
        }

        /// Echo removed in a window with no talker (capture vs output level).
        fn erle_db(&self, from: f32, to: f32) -> f64 {
            level_db(&self.capture, from, to) - level_db(&self.output, from, to)
        }

        /// Output level while the late talker talks.
        fn talker_db(&self) -> f64 {
            level_db(&self.output, 3.5, 5.0)
        }

        fn report(&self, name: &str) {
            let seconds = self.capture.len() / RATE;
            let per_second: Vec<String> = (0..seconds)
                .map(|s| {
                    let (from, to) = (s as f32, s as f32 + 1.0);
                    format!(
                        "{:.0}/{:.0}",
                        level_db(&self.capture, from, to),
                        level_db(&self.output, from, to)
                    )
                })
                .collect();
            eprintln!(
                "{name}: capture/output dB per second [{}], {:?}",
                per_second.join(" "),
                self.voice.stats(),
            );
        }
    }

    const DEVICE_48K: Option<u32> = Some(AUDIO_SAMPLE_RATE);
    const LATE_SPEECH: Option<(f32, f32)> = Some((3.0, 5.0));

    #[test]
    fn shipped_chain_cancels_echo_after_converging_on_double_talk() {
        let room = run(voice_config(), 5.0, DEVICE_48K, false, Some((0.0, 2.0)));
        room.report("double talk then echo only");
        let erle = room.erle_db(3.0, 5.0);
        assert!(
            erle >= 30.0,
            "echo reduced by only {erle:.1} dB once the talker stopped"
        );
        let residual = level_db(&room.output, 3.0, 5.0);
        assert!(residual <= -45.0, "residual echo at {residual:.1} dBFS");
    }

    #[test]
    fn shipped_chain_cancels_echo_right_after_the_mic_opens() {
        let room = run(voice_config(), 2.0, DEVICE_48K, false, None);
        room.report("echo only from mic-on");
        let erle = room.erle_db(0.5, 2.0);
        assert!(
            erle >= 30.0,
            "echo reduced by only {erle:.1} dB after mic-on"
        );
    }

    #[test]
    fn double_talk_keeps_speech_level_on_the_shipped_chain() {
        let double_talk = run(voice_config(), 5.0, DEVICE_48K, false, LATE_SPEECH);
        double_talk.report("double talk");
        let single_talk = run(voice_config(), 5.0, DEVICE_48K, true, LATE_SPEECH);
        single_talk.report("single talk");
        let erle = double_talk.erle_db(2.0, 3.0);
        assert!(erle >= 30.0, "echo reduced by only {erle:.1} dB after 2 s");
        let drop = single_talk.talker_db() - double_talk.talker_db();
        assert!(drop < 3.0, "double talk lowered the talker by {drop:.1} dB");
    }

    #[test]
    fn shipped_chain_converges_when_the_output_runs_at_44k1() {
        let room = run(voice_config(), 3.0, Some(44_100), false, None);
        room.report("44.1 kHz output");
        let erle = room.erle_db(2.0, 3.0);
        assert!(
            erle >= 30.0,
            "echo reduced by only {erle:.1} dB at 44.1 kHz"
        );
        let stats = room.voice.stats();
        assert_eq!(stats.playback_streams, 1);
        assert!(stats.echo_delay_ms.is_some(), "{stats:?}");
        assert_eq!(
            stats.echo_return_loss_enhancement_db, None,
            "AEC3 reports ERLE every 10 s"
        );
    }

    #[test]
    fn silent_playback_leaves_speech_as_the_chain_without_aec_does() {
        let room = run(voice_config(), 5.0, DEVICE_48K, true, LATE_SPEECH);
        room.report("silent playback");
        let baseline = run(without_aec(), 5.0, DEVICE_48K, true, LATE_SPEECH);
        let stats = room.voice.stats();
        assert_eq!(stats.capture_frames, 500);
        assert!(stats.reference_frames >= 499, "{stats:?}");
        let drop = baseline.talker_db() - room.talker_db();
        assert!(
            drop < 3.0,
            "AEC lowered the talker by {drop:.1} dB with silent playback"
        );
    }

    #[test]
    fn missing_reference_leaves_speech_as_the_chain_without_aec_does() {
        let room = run(voice_config(), 5.0, None, false, LATE_SPEECH);
        room.report("no output stream");
        let baseline = run(without_aec(), 5.0, None, false, LATE_SPEECH);
        let stats = room.voice.stats();
        assert_eq!(stats.capture_frames, 500);
        assert_eq!((stats.reference_frames, stats.playback_streams), (0, 0));
        assert_eq!(
            (stats.echo_delay_ms, stats.echo_return_loss_enhancement_db),
            (None, None)
        );
        let drop = baseline.talker_db() - room.talker_db();
        assert!(
            drop < 3.0,
            "AEC lowered the talker by {drop:.1} dB without a reference"
        );
    }

    #[test]
    fn output_device_switch_resets_and_the_tap_keeps_feeding() {
        let mut room = Room::new(voice_config(), 6.0, DEVICE_48K, false, None);
        room.run_until(3.0);
        room.report("before switch");
        let before = room.erle_db(2.0, 3.0);
        // RdAudioPlayer::set_output_device order: the new stream starts, then
        // the old one is dropped.
        let next = Speaker::new(&room.queue, 44_100);
        let previous = room.speaker.replace(next);
        drop(previous);
        room.run_until(6.0);
        room.report("after switch");
        let after = room.erle_db(5.0, 6.0);
        assert_eq!(room.voice.stats().playback_streams, 2);
        assert!(
            before >= 30.0,
            "echo reduced by only {before:.1} dB before the switch"
        );
        assert!(
            after >= 30.0,
            "echo reduced by only {after:.1} dB after the switch"
        );
    }

    #[test]
    fn reference_gap_is_counted_and_the_canceller_keeps_running() {
        let queue = AudioQueue::default();
        let mut voice = VoiceProcessor::new(&queue).unwrap();
        let mut renderer = AudioRenderer::new(queue.clone(), 48_000, 2);
        let mut frame = [0.0; MIC_FRAME_SAMPLES];
        renderer.render(&mut [0.0; 960]);
        voice.process(&mut frame).unwrap();
        for _ in 0..80 {
            renderer.render(&mut [0.0; 960]);
        }
        voice.process(&mut frame).unwrap();
        let at_gap = voice.stats();
        assert_eq!(at_gap.reference_gaps, 1, "{at_gap:?}");
        assert!(at_gap.reference_dropped_samples > 0);
        renderer.render(&mut [0.0; 960]);
        voice.process(&mut frame).unwrap();
        let stats = voice.stats();
        assert_eq!(stats.reference_gaps, 1, "no second gap without new drops");
        assert_eq!(stats.capture_frames, 3);
        assert_eq!(
            stats.reference_frames,
            at_gap.reference_frames + 1,
            "the reference resumes with what played after the gap"
        );
    }

    #[test]
    fn delay_hint_sums_playback_and_capture_latency() {
        let queue = AudioQueue::default();
        let mut voice = VoiceProcessor::new(&queue).unwrap();
        let mut renderer = AudioRenderer::new(queue.clone(), 48_000, 2);
        renderer.render(&mut [0.0; 960]);
        renderer.note_playback_latency(Duration::from_millis(20));
        let mut frame = [0.0; MIC_FRAME_SAMPLES];
        voice.process(&mut frame).unwrap();
        assert_eq!(voice.stats().stream_delay_ms, Some(20));
        voice.set_capture_latency(Some(Duration::from_millis(12)));
        voice.process(&mut frame).unwrap();
        assert_eq!(voice.stats().stream_delay_ms, Some(32));
        voice.set_capture_latency(Some(Duration::from_millis(14)));
        voice.process(&mut frame).unwrap();
        assert_eq!(
            voice.stats().stream_delay_ms,
            Some(32),
            "below one AEC3 block"
        );
    }

    #[test]
    fn voice_processor_moves_to_a_capture_thread() {
        fn assert_send<T: Send>() {}
        assert_send::<VoiceProcessor>();
    }
}
