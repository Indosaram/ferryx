//! Codec, jitter buffer and concealment end to end over a simulated link.
//! Inputs are synthetic, every random choice comes from a seeded generator and
//! time is simulated, so each run is bit-for-bit repeatable and nothing sleeps.

use std::f64::consts::{PI, TAU};
use std::ops::Range;
use std::sync::OnceLock;

use ferryx_rd_voice::{
    EncodedTick, FrameKind, PushOutcome, VoiceDecoder, VoiceEncoder, VoiceStats, FRAME_SAMPLES,
    FRAME_US, MAX_OPUS_BYTES, MIC_FLAG_TALKSPURT_START, SAMPLE_RATE,
};

const BASE_DELAY_US: u64 = 5_000;
/// The receiver pulls 7 ms into each 10 ms tick, after that tick's packet
/// arrived on an unimpaired link.
const PULL_PHASE_US: u64 = 7_000;

/// xorshift64*
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next_u64() as u8).collect()
    }
}

/// Voiced, speech-like signal: pitch gliding around 170 Hz, harmonics up to
/// 3.8 kHz shaped by three formants, in 190 ms syllables split by 50 ms pauses.
fn speech_like(frames: usize) -> Vec<f32> {
    const FORMANTS: [(f64, f64, f64); 3] = [
        (700.0, 110.0, 1.0),
        (1_220.0, 140.0, 0.6),
        (2_600.0, 200.0, 0.3),
    ];
    let rate = f64::from(SAMPLE_RATE);
    let mut phase = 0.0;
    (0..frames * FRAME_SAMPLES)
        .map(|i| {
            let t = i as f64 / rate;
            let f0 = 170.0 + 30.0 * (TAU * 0.7 * t).sin();
            phase += f0 / rate;
            let syllable = t % 0.24;
            if syllable >= 0.19 {
                return 0.0;
            }
            let envelope = (PI * syllable / 0.19).sin();
            let mut sample = 0.0;
            let mut k = 1.0;
            while k * f0 < 3_800.0 {
                let amplitude: f64 = FORMANTS
                    .iter()
                    .map(|&(center, width, gain)| {
                        gain / (1.0 + ((k * f0 - center) / width).powi(2))
                    })
                    .sum::<f64>()
                    + 0.02;
                sample += amplitude * (TAU * k * phase).sin();
                k += 1.0;
            }
            (0.1 * envelope * sample) as f32
        })
        .collect()
}

fn encode(input: &[f32]) -> Vec<EncodedTick> {
    let mut encoder = VoiceEncoder::new().unwrap();
    input
        .chunks_exact(FRAME_SAMPLES)
        .map(|chunk| encoder.encode_10ms(chunk.try_into().unwrap()).unwrap())
        .collect()
}

struct Pull {
    pcm: [f32; FRAME_SAMPLES],
    stats: VoiceStats,
    /// `buffered_ms` after this tick's packets were pushed, before the pull.
    buffered_before_ms: u16,
}

/// Sends tick `i`'s packet at `i * 10 ms`, through a link that adds 5 ms plus
/// `extra_delay(i)` (None drops it), and pulls once per tick plus `tail` more.
fn simulate(
    ticks: &[EncodedTick],
    mut extra_delay: impl FnMut(usize) -> Option<u64>,
    tail: usize,
) -> Vec<Pull> {
    let mut in_flight: Vec<(u64, usize)> = ticks
        .iter()
        .enumerate()
        .filter_map(|(i, tick)| {
            let delay = extra_delay(i);
            tick.opus.as_ref()?;
            Some((i as u64 * FRAME_US + BASE_DELAY_US + delay?, i))
        })
        .collect();
    in_flight.sort_unstable();
    let mut decoder = VoiceDecoder::new().unwrap();
    let mut next = 0;
    (0..ticks.len() + tail)
        .map(|k| {
            let now = k as u64 * FRAME_US + PULL_PHASE_US;
            while let Some(&(arrival, i)) =
                in_flight.get(next).filter(|(arrival, _)| *arrival <= now)
            {
                let tick = &ticks[i];
                let opus = tick.opus.clone().unwrap();
                let outcome = decoder.push(
                    tick.frame_seq,
                    tick.flags,
                    i as u64 * FRAME_US,
                    opus,
                    arrival,
                );
                assert_ne!(outcome, PushOutcome::Invalid, "encoder output rejected");
                next += 1;
            }
            let buffered_before_ms = decoder.stats().buffered_ms;
            let pcm = decoder.pull_10ms();
            assert!(
                pcm.iter().all(|s| s.is_finite()),
                "pull {k} produced a non-finite sample"
            );
            Pull {
                pcm,
                stats: decoder.stats(),
                buffered_before_ms,
            }
        })
        .collect()
}

fn codec_delay() -> usize {
    opus::Encoder::new(SAMPLE_RATE, opus::Channels::Mono, opus::Application::Voip)
        .unwrap()
        .get_lookahead()
        .unwrap() as usize
}

/// Every packet decoded in order by a decoder that never missed one: what a
/// perfect link plays for each `frame_seq`.
fn ideal_decode(ticks: &[EncodedTick]) -> Vec<Option<[f32; FRAME_SAMPLES]>> {
    let mut decoder = opus::Decoder::new(SAMPLE_RATE, opus::Channels::Mono).unwrap();
    ticks
        .iter()
        .map(|tick| {
            let packet = tick.opus.as_ref()?;
            let mut pcm = [0.0; FRAME_SAMPLES];
            let samples = decoder.decode_float(packet, &mut pcm, false).unwrap();
            assert_eq!(samples, FRAME_SAMPLES);
            Some(pcm)
        })
        .collect()
}

/// SNR in dB of every pull that played a frame at or after `from_seq`,
/// against `wanted(frame_seq)`.
fn snr_db<'a>(pulls: &[Pull], from_seq: u32, wanted: impl Fn(usize) -> Option<&'a [f32]>) -> f64 {
    let (mut signal, mut error) = (0.0f64, 0.0f64);
    for pull in pulls {
        let Some(seq) = pull.stats.last_pull_seq.filter(|&seq| seq >= from_seq) else {
            continue;
        };
        let Some(want) = wanted(seq as usize) else {
            continue;
        };
        for (&want, &got) in want.iter().zip(&pull.pcm) {
            signal += f64::from(want).powi(2);
            error += f64::from(want - got).powi(2);
        }
    }
    10.0 * (signal / error).log10()
}

/// What the jitter buffer, FEC and concealment add on top of the codec: the
/// played frames against an ideal decode of the same packets.
fn playout_snr(ideal: &[Option<[f32; FRAME_SAMPLES]>], pulls: &[Pull], from_seq: u32) -> f64 {
    snr_db(pulls, from_seq, |seq| {
        ideal.get(seq)?.as_ref().map(|pcm| &pcm[..])
    })
}

/// Each played frame at its `frame_seq`; frames that never played stay zero.
fn played_by_seq(pulls: &[Pull], frames: usize) -> Vec<f32> {
    let mut played = vec![0.0; frames * FRAME_SAMPLES];
    for pull in pulls {
        let seq = pull.stats.last_pull_seq.map(|seq| seq as usize);
        if let Some(seq) = seq.filter(|&seq| seq < frames) {
            played[seq * FRAME_SAMPLES..(seq + 1) * FRAME_SAMPLES].copy_from_slice(&pull.pcm);
        }
    }
    played
}

const SPEECH_FRAMES: usize = 600;
/// Frames the input-referenced SNR covers: the second half of the clip.
const MEASURED: Range<usize> = 300..600;
/// The equalizer spans +-4 ms around the encoder lookahead: 385 taps.
const EQUALIZER_HALF_SPAN: usize = 192;

/// Input-referenced fidelity with every linear time-invariant difference
/// between input and output removed (delay, the resampler's fractional delay,
/// the VOIP high-pass): a least-squares FIR from input to output, fitted once
/// on the clean link. What it leaves is coding noise and, on an impaired
/// link, concealment error.
struct Equalizer {
    taps: Vec<f64>,
    /// Input delay of `taps[0]` in samples.
    first_lag: usize,
}

impl Equalizer {
    fn fit(input: &[f32], output: &[f32], frames: Range<usize>, center: usize) -> Self {
        let first_lag = center - EQUALIZER_HALF_SPAN;
        let n = 2 * EQUALIZER_HALF_SPAN + 1;
        let (a, b) = (frames.start * FRAME_SAMPLES, frames.end * FRAME_SAMPLES);
        let x = |t: usize, lag: usize| f64::from(input[t - first_lag - lag]);
        // Normal equations r * taps = p, r[i][j] = sum over t of x(t, i) * x(t, j).
        // Each diagonal of r is the one above it with the window slid by one sample.
        let mut r = vec![0.0; n * n];
        for (j, cell) in r[..n].iter_mut().enumerate() {
            *cell = (a..b).map(|t| x(t, 0) * x(t, j)).sum();
        }
        for i in 0..n - 1 {
            for j in i..n - 1 {
                r[(i + 1) * n + j + 1] =
                    r[i * n + j] + x(a - 1, i) * x(a - 1, j) - x(b - 1, i) * x(b - 1, j);
            }
        }
        for i in 0..n {
            for j in 0..i {
                r[i * n + j] = r[j * n + i];
            }
        }
        let ridge = 1e-6 * (0..n).map(|i| r[i * n + i]).sum::<f64>() / n as f64;
        for i in 0..n {
            r[i * n + i] += ridge;
        }
        let p: Vec<f64> = (0..n)
            .map(|i| (a..b).map(|t| f64::from(output[t]) * x(t, i)).sum())
            .collect();
        Self {
            taps: solve_positive_definite(r, &p),
            first_lag,
        }
    }

    fn snr(&self, input: &[f32], output: &[f32], frames: Range<usize>) -> f64 {
        let (a, b) = (frames.start * FRAME_SAMPLES, frames.end * FRAME_SAMPLES);
        let (mut signal, mut error) = (0.0f64, 0.0f64);
        for (t, &got) in (a..b).zip(&output[a..b]) {
            let want: f64 = self
                .taps
                .iter()
                .enumerate()
                .map(|(lag, tap)| tap * f64::from(input[t - self.first_lag - lag]))
                .sum();
            signal += want * want;
            error += (f64::from(got) - want).powi(2);
        }
        10.0 * (signal / error).log10()
    }
}

/// Solves `a * x = b` for a symmetric positive definite row-major `a` (Cholesky).
fn solve_positive_definite(mut a: Vec<f64>, b: &[f64]) -> Vec<f64> {
    let n = b.len();
    for j in 0..n {
        let d = (a[j * n + j] - (0..j).map(|k| a[j * n + k].powi(2)).sum::<f64>()).sqrt();
        a[j * n + j] = d;
        for i in j + 1..n {
            let s = a[i * n + j] - (0..j).map(|k| a[i * n + k] * a[j * n + k]).sum::<f64>();
            a[i * n + j] = s / d;
        }
    }
    let mut z = Vec::with_capacity(n);
    for (i, &bi) in b.iter().enumerate() {
        let s: f64 = a[i * n..i * n + i].iter().zip(&z).map(|(l, z)| l * z).sum();
        z.push((bi - s) / a[i * n + i]);
    }
    let mut x = vec![0.0; n];
    for i in (0..n).rev() {
        let s: f64 = (i + 1..n).map(|k| a[k * n + i] * x[k]).sum();
        x[i] = (z[i] - s) / a[i * n + i];
    }
    x
}

struct CleanLink {
    input: Vec<f32>,
    ticks: Vec<EncodedTick>,
    ideal: Vec<Option<[f32; FRAME_SAMPLES]>>,
    pulls: Vec<Pull>,
    equalizer: Equalizer,
}

/// The speech clip over an unimpaired link, and the equalizer fitted on it.
fn clean_link() -> &'static CleanLink {
    static LINK: OnceLock<CleanLink> = OnceLock::new();
    LINK.get_or_init(|| {
        let input = speech_like(SPEECH_FRAMES);
        let ticks = encode(&input);
        let pulls = simulate(&ticks, |_| Some(0), 3);
        let played = played_by_seq(&pulls, SPEECH_FRAMES);
        let equalizer = Equalizer::fit(&input, &played, MEASURED, codec_delay());
        CleanLink {
            ideal: ideal_decode(&ticks),
            input,
            ticks,
            pulls,
            equalizer,
        }
    })
}

fn kinds(pulls: &[Pull]) -> impl Iterator<Item = FrameKind> + '_ {
    pulls.iter().map(|pull| pull.stats.last_pull)
}

fn first_decoded(pulls: &[Pull]) -> usize {
    kinds(pulls)
        .position(|kind| kind == FrameKind::Decoded)
        .unwrap()
}

fn peak(pulls: &[Pull]) -> f32 {
    pulls
        .iter()
        .flat_map(|pull| pull.pcm.iter())
        .fold(0.0, |peak, s| peak.max(s.abs()))
}

#[test]
fn clean_round_trip_keeps_speech_above_20_db() {
    let link = clean_link();
    assert!(
        link.ticks.iter().all(|tick| tick.opus.is_some()),
        "DTX cut into speech"
    );
    let order: Vec<u32> = link
        .pulls
        .iter()
        .filter_map(|pull| pull.stats.last_pull_seq)
        .collect();
    assert_eq!(order, (0..SPEECH_FRAMES as u32).collect::<Vec<_>>());
    // Past the first frame's fade-in, playout is the ideal decode bit for bit.
    for pull in &link.pulls {
        if let Some(seq) = pull.stats.last_pull_seq.filter(|&seq| seq > 0) {
            assert!(
                Some(pull.pcm) == link.ideal[seq as usize],
                "frame {seq} differs from an ideal decode"
            );
        }
    }
    let played = played_by_seq(&link.pulls, SPEECH_FRAMES);
    let snr = link.equalizer.snr(&link.input, &played, MEASURED);
    let stats = link.pulls.last().unwrap().stats;
    eprintln!("clean: input-referenced snr {snr:.1} dB, {stats:?}");
    assert!(snr >= 20.0, "input-referenced SNR {snr:.1} dB");
    assert_eq!(
        (stats.fec_frames, stats.plc_frames, stats.late_packets),
        (0, 0, 0)
    );
}

#[test]
fn five_percent_random_loss_stays_continuous_with_fec() {
    let link = clean_link();
    let mut rng = Rng(0x5EED_0005);
    let mut lost = 0;
    let pulls = simulate(
        &link.ticks,
        |_| {
            let keep = rng.unit() >= 0.05;
            lost += usize::from(!keep);
            keep.then_some(0)
        },
        3,
    );
    let start = first_decoded(&pulls);
    let silent = kinds(&pulls[start..SPEECH_FRAMES])
        .filter(|&kind| kind == FrameKind::Silence)
        .count();
    let playout = playout_snr(&link.ideal, &pulls, 1);
    let played = played_by_seq(&pulls, SPEECH_FRAMES);
    let snr = link.equalizer.snr(&link.input, &played, MEASURED);
    let stats = pulls.last().unwrap().stats;
    eprintln!(
        "5% loss: {lost} packets lost, input-referenced snr {snr:.1} dB, playout snr {playout:.1} dB, {stats:?}"
    );
    assert_eq!(silent, 0, "a pull came back without audio mid-speech");
    assert!(stats.fec_frames > 0, "FEC never used");
    assert!(stats.loss_permille > 0, "loss not reported");
    assert!(
        snr >= 12.0,
        "input-referenced SNR under 5 % loss {snr:.1} dB"
    );
    assert!(
        playout >= 12.0,
        "playout SNR under 5 % loss {playout:.1} dB"
    );
}

#[test]
fn jitter_spike_drains_back_below_60_ms_then_toward_target() {
    let input = speech_like(1_000);
    let ticks = encode(&input);
    let mut rng = Rng(0x5EED_0030);
    // 2 s of up to 30 ms of random extra delay (packets reorder), then clean.
    let pulls = simulate(
        &ticks,
        |tick| {
            Some(if (200..400).contains(&tick) {
                rng.below(30_001)
            } else {
                0
            })
        },
        3,
    );
    let start = first_decoded(&pulls);
    let silent = kinds(&pulls[start..ticks.len()])
        .filter(|&kind| kind == FrameKind::Silence)
        .count();
    let worst = pulls[200..ticks.len()]
        .iter()
        .map(|pull| pull.buffered_before_ms)
        .max()
        .unwrap();
    let settled = pulls[600..ticks.len()]
        .iter()
        .map(|pull| pull.buffered_before_ms)
        .max()
        .unwrap();
    let tail = pulls[900..ticks.len()]
        .iter()
        .map(|pull| pull.buffered_before_ms)
        .max()
        .unwrap();
    let stats = pulls.last().unwrap().stats;
    eprintln!(
        "jitter: worst {worst} ms, after 200 pulls {settled} ms, last second {tail} ms, {stats:?}"
    );
    assert_eq!(silent, 0, "a pull came back without audio mid-speech");
    assert!(
        settled <= 60,
        "still {settled} ms buffered 200 pulls after the spike"
    );
    assert!(
        tail <= 30,
        "catch-up left {tail} ms buffered once the jitter was forgotten"
    );
    assert!(stats.dropped_frames > 0, "catch-up never dropped a frame");
}

#[test]
fn dtx_pause_plays_silence_without_plc() {
    let speech = speech_like(100);
    let mut input = speech.clone();
    input.resize(input.len() + 100 * FRAME_SAMPLES, 0.0);
    input.extend(&speech);
    let ticks = encode(&input);
    let suppressed = ticks[100..200]
        .iter()
        .filter(|tick| tick.opus.is_none())
        .count();
    for pair in ticks.windows(2) {
        if pair[0].opus.is_none() && pair[1].opus.is_some() {
            assert_eq!(
                pair[1].flags, MIC_FLAG_TALKSPURT_START,
                "tick {}",
                pair[1].frame_seq
            );
        }
    }
    let pulls = simulate(&ticks, |_| Some(0), 3);
    let pause = &pulls[115..200];
    let quiet = peak(pause);
    let silent = kinds(pause)
        .filter(|&kind| kind == FrameKind::Silence)
        .count();
    let resumed = kinds(&pulls[200..300])
        .filter(|&kind| kind == FrameKind::Decoded)
        .count();
    let stats = pulls.last().unwrap().stats;
    eprintln!(
        "dtx: {suppressed} suppressed ticks, pause peak {quiet:e}, {silent} silent pulls, {resumed} decoded after, {stats:?}"
    );
    assert!(
        suppressed >= 50,
        "DTX suppressed only {suppressed} of 100 silent ticks"
    );
    assert!(quiet < 1e-3, "the pause peaked at {quiet}");
    assert!(
        silent >= 40,
        "only {silent} pulls of the pause were silence"
    );
    assert_eq!((stats.plc_frames, stats.fec_frames), (0, 0));
    // The stream's own ticks; the tail after its last packet is a dead link.
    let reported = pulls[..ticks.len()]
        .iter()
        .map(|pull| pull.stats.loss_permille)
        .max();
    assert_eq!(reported, Some(0), "a DTX pause was reported as loss");
    assert!(resumed >= 90, "speech came back in {resumed} of 100 pulls");
}

#[test]
fn burst_beyond_the_hard_max_stays_within_120_ms() {
    let input = speech_like(400);
    let ticks = encode(&input);
    // A 1.5 s stall releases 150 packets at once.
    let pulls = simulate(
        &ticks,
        |tick| {
            Some(if (100..250).contains(&tick) {
                (250 - tick as u64) * FRAME_US
            } else {
                0
            })
        },
        3,
    );
    let worst = pulls
        .iter()
        .map(|pull| pull.buffered_before_ms)
        .max()
        .unwrap();
    let stats = pulls.last().unwrap().stats;
    let resumed = kinds(&pulls[250..400])
        .filter(|&kind| kind == FrameKind::Decoded)
        .count();
    eprintln!("burst: worst {worst} ms, {resumed} decoded after, {stats:?}");
    assert!(worst <= 120, "{worst} ms buffered");
    assert!(
        stats.dropped_frames >= 150 - 12,
        "dropped {}",
        stats.dropped_frames
    );
    assert!(
        resumed >= 100,
        "only {resumed} decoded pulls after the burst"
    );
}

#[test]
fn half_a_second_of_total_loss_conceals_then_goes_silent_then_recovers() {
    let input = speech_like(300);
    let ticks = encode(&input);
    let pulls = simulate(&ticks, |tick| (!(100..150).contains(&tick)).then_some(0), 3);
    let outage: Vec<FrameKind> = kinds(&pulls[100..150]).collect();
    let concealed = outage
        .iter()
        .take_while(|&&kind| kind == FrameKind::Expand)
        .count();
    let recovered = kinds(&pulls[150..])
        .position(|kind| kind == FrameKind::Decoded)
        .unwrap();
    let stats = pulls[160].stats;
    eprintln!("outage: {concealed} concealed then silent, decoded again after {recovered} pulls, {stats:?}");
    assert!(concealed >= 1, "the outage started with {:?}", outage[0]);
    assert!(
        outage[concealed..]
            .iter()
            .all(|&kind| kind == FrameKind::Silence),
        "{outage:?}"
    );
    // The first silent pull fades out of the concealment; the rest are zeros.
    assert_eq!(
        peak(&pulls[101 + concealed..150]),
        0.0,
        "the silence was not silent"
    );
    assert!(recovered <= 2, "took {recovered} pulls to recover");
    let dead: Vec<u16> = pulls[100..150]
        .iter()
        .map(|pull| pull.stats.loss_permille)
        .collect();
    assert!(
        dead.windows(2).all(|pair| pair[1] > pair[0]),
        "loss did not climb while the link was dead: {dead:?}"
    );
    // Once packets flow again the dead ticks resolve into the 50 lost frames:
    // 100 played, 50 lost, 11 played.
    assert_eq!(stats.loss_permille, (50 * 1000 / 161) as u16);
}

#[test]
fn loss_reaches_1000_permille_while_the_link_stays_dead() {
    let input = speech_like(300);
    let ticks = encode(&input);
    let pulls = simulate(&ticks, |tick| (tick < 100).then_some(0), 200);
    let dead: Vec<u16> = pulls[100..]
        .iter()
        .map(|pull| pull.stats.loss_permille)
        .collect();
    assert!(dead.windows(2).all(|pair| pair[1] >= pair[0]), "{dead:?}");
    assert_eq!(dead.last(), Some(&1000));
}

#[test]
fn garbage_packets_are_rejected_or_concealed_and_never_panic() {
    let input = speech_like(300);
    let ticks = encode(&input);
    let mut decoder = VoiceDecoder::new().unwrap();
    let mut twenty_ms =
        opus::Encoder::new(SAMPLE_RATE, opus::Channels::Mono, opus::Application::Voip).unwrap();
    let long_frame = twenty_ms
        .encode_vec_float(&[0.1; 960], MAX_OPUS_BYTES)
        .unwrap();
    for bad in [
        Vec::new(),
        vec![0x03],
        vec![0xAA; MAX_OPUS_BYTES + 1],
        long_frame,
    ] {
        assert_eq!(decoder.push(0, 0, 0, bad, 0), PushOutcome::Invalid);
    }
    assert_eq!(decoder.pull_10ms(), [0.0; FRAME_SAMPLES]);

    let mut rng = Rng(0xBAD_5EED);
    let push_tick = |decoder: &mut VoiceDecoder, i: usize, garbage: bool, rng: &mut Rng| {
        let tick = &ticks[i];
        if let Some(opus) = &tick.opus {
            let payload = if garbage {
                let len = 1 + rng.below(MAX_OPUS_BYTES as u64) as usize;
                rng.bytes(len)
            } else {
                opus.clone()
            };
            let now = i as u64 * FRAME_US;
            decoder.push(
                tick.frame_seq,
                tick.flags,
                now,
                payload,
                now + BASE_DELAY_US,
            );
        }
    };
    // Every seventh payload is random bytes; everything else is real.
    for i in 0..100 {
        push_tick(&mut decoder, i, i % 7 == 3, &mut rng);
        assert!(decoder.pull_10ms().iter().all(|s| s.is_finite()));
    }
    let stats = decoder.stats();
    eprintln!("garbage payloads: {stats:?}");
    assert!(stats.invalid_packets > 0);
    assert!(
        stats.fec_frames + stats.plc_frames > 0,
        "garbage frames were not concealed"
    );

    // Frames with random sequence numbers, flags and bytes.
    for _ in 0..500 {
        let len = rng.below(MAX_OPUS_BYTES as u64 + 2) as usize;
        let payload = rng.bytes(len);
        let seq = rng.next_u64() as u32;
        decoder.push(
            seq,
            rng.next_u64() as u8,
            rng.next_u64(),
            payload,
            1_000_000 + rng.below(1_000_000),
        );
        assert!(decoder.pull_10ms().iter().all(|s| s.is_finite()));
    }

    // The real stream comes back and plays again.
    let mut decoded = None;
    for i in 100..200 {
        push_tick(&mut decoder, i, false, &mut rng);
        decoder.pull_10ms();
        if decoder.stats().last_pull == FrameKind::Decoded {
            decoded = Some(i - 100);
            break;
        }
    }
    eprintln!(
        "garbage recovery: decoded after {decoded:?} ticks, {:?}",
        decoder.stats()
    );
    assert!(decoded.is_some_and(|n| n < 30), "no recovery: {decoded:?}");
}

#[test]
fn sequence_wrap_and_duplicates_play_every_frame() {
    let input = speech_like(200);
    let ticks = encode(&input);
    let first = u32::MAX - 99;
    let mut decoder = VoiceDecoder::new().unwrap();
    for (i, tick) in ticks.iter().enumerate() {
        let seq = first.wrapping_add(tick.frame_seq);
        if let Some(opus) = &tick.opus {
            let now = i as u64 * FRAME_US;
            assert_eq!(
                decoder.push(seq, tick.flags, now, opus.clone(), now + BASE_DELAY_US),
                PushOutcome::Accepted
            );
            assert_eq!(
                decoder.push(seq, tick.flags, now, opus.clone(), now + BASE_DELAY_US),
                PushOutcome::Duplicate
            );
        }
        decoder.pull_10ms();
        assert_eq!(decoder.stats().last_pull_seq, Some(seq), "tick {i}");
    }
    let stats = decoder.stats();
    assert_eq!(stats.last_frame_seq, first.wrapping_add(199));
    assert_eq!(
        (stats.fec_frames, stats.plc_frames, stats.expand_frames),
        (0, 0, 0)
    );
    let late = decoder.push(
        first.wrapping_add(150),
        0,
        0,
        ticks[150].opus.clone().unwrap(),
        2_000_000,
    );
    assert_eq!(late, PushOutcome::Late);
}

#[test]
fn a_restarted_encoder_is_followed_even_without_its_first_packet() {
    let input = speech_like(300);
    let old = encode(&input);
    let new = encode(&input[..100 * FRAME_SAMPLES]);
    let mut decoder = VoiceDecoder::new().unwrap();
    let mut now = 0;
    for tick in &old {
        now += FRAME_US;
        decoder.push(
            tick.frame_seq,
            tick.flags,
            now,
            tick.opus.clone().unwrap(),
            now + BASE_DELAY_US,
        );
        decoder.pull_10ms();
    }
    let mut resumed = None;
    // The new encoder's first packet (the flagged one) is lost.
    for (i, tick) in new.iter().enumerate().skip(1) {
        now += FRAME_US;
        decoder.push(
            tick.frame_seq,
            tick.flags,
            now,
            tick.opus.clone().unwrap(),
            now + BASE_DELAY_US,
        );
        decoder.pull_10ms();
        if decoder.stats().last_pull == FrameKind::Decoded && decoder.stats().last_frame_seq < 100 {
            resumed = Some(i);
            break;
        }
    }
    eprintln!(
        "restart: resumed at new tick {resumed:?}, {:?}",
        decoder.stats()
    );
    assert!(resumed.is_some_and(|tick| tick <= 4), "{resumed:?}");
}
