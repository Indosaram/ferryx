//! Host side: adaptive jitter buffer, FEC/PLC and catch-up for one guest.
use std::collections::VecDeque;

use opus::{Channels, Decoder};

use crate::jitter::JitterEstimator;
use crate::{FRAME_SAMPLES, MAX_OPUS_BYTES, MIC_FLAG_TALKSPURT_START, SAMPLE_RATE};

/// Hard cap on buffered audio (120 ms); the oldest frames are dropped first.
const MAX_BUFFER_FRAMES: usize = 12;
/// Catch-up starts once the buffer holds more than target + 20 ms.
const CATCH_UP_MARGIN_FRAMES: usize = 2;
/// Frames the decoder may extrapolate while the buffer is empty before the
/// output goes silent and the buffer refills to its target.
const MAX_EXPAND_FRAMES: u8 = 6;
/// A decoded frame quieter than this RMS (about -50 dBFS) is silence: catch-up
/// may drop it without an audible cut.
const SILENT_RMS: f32 = 0.003_16;
/// Samples over which the output is ramped across a splice (into or out of
/// silence, or after skipped audio) so it never steps.
const SPLICE_RAMP: usize = 96;
/// Played frames whose outcome feeds `loss_permille` (2 s).
const LOSS_WINDOW: usize = 200;
/// Consecutive packets more than 120 ms behind the playout position after
/// which the decoder follows them: the sender's count restarted and its first
/// packet was lost, or a stray frame moved the playout position ahead.
const RESYNC_AFTER_FAR_BEHIND: u8 = 3;

/// What [`VoiceDecoder::push`] did with a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    Accepted,
    /// Its frame was already played or concealed.
    Late,
    /// A packet for this `frame_seq` is already buffered.
    Duplicate,
    /// Not a 1..=400 byte Opus packet holding exactly one 10 ms frame; its
    /// frame is treated as lost.
    Invalid,
}

/// Where the samples of one [`VoiceDecoder::pull_10ms`] came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FrameKind {
    /// Nothing to play: before the first packet, in a DTX pause, or while the
    /// buffer refills after running dry.
    #[default]
    Silence,
    /// Decoded from the packet for this frame.
    Decoded,
    /// Rebuilt from the in-band FEC of the next packet; this frame's packet was lost.
    Fec,
    /// Concealed by the decoder's PLC; this frame's packet was lost.
    Plc,
    /// The buffer ran dry mid-talkspurt: the decoder extrapolated 10 ms
    /// without consuming a `frame_seq`, adding 10 ms of buffering. Whether the
    /// packet is late, lost or the talker paused is not known yet.
    Expand,
}

/// A snapshot for the host's `MicStats` and diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VoiceStats {
    /// Lost frames per 1000 among the last 2 s of played frames (FEC and PLC
    /// frames are lost ones; DTX pauses do not count).
    pub loss_permille: u16,
    pub fec_frames: u32,
    pub plc_frames: u32,
    pub expand_frames: u32,
    /// Frames discarded by catch-up or by the 120 ms cap.
    pub dropped_frames: u32,
    /// Late and duplicate packets.
    pub late_packets: u32,
    /// Packets rejected by `push` or that failed to decode.
    pub invalid_packets: u32,
    /// Audio between the playout position and the newest packet.
    pub buffered_ms: u16,
    pub target_ms: u16,
    /// `frame_seq` and `capture_us` of the last frame played from its own packet.
    pub last_frame_seq: u32,
    pub last_capture_us: u64,
    pub last_pull: FrameKind,
    /// The `frame_seq` the last pull played, if it played one.
    pub last_pull_seq: Option<u32>,
}

struct Packet {
    flags: u8,
    capture_us: u64,
    opus: Vec<u8>,
}

impl Packet {
    fn starts_talkspurt(&self) -> bool {
        self.flags & MIC_FLAG_TALKSPURT_START != 0
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// No packet yet.
    Idle,
    /// Silent until the buffer reaches its target.
    Prefetch,
    Playing,
}

struct Played {
    kind: FrameKind,
    seq: Option<u32>,
    capture_us: Option<u64>,
}

impl Played {
    const SILENCE: Self = Self {
        kind: FrameKind::Silence,
        seq: None,
        capture_us: None,
    };

    fn slot(kind: FrameKind, seq: u32) -> Self {
        Self {
            kind,
            seq: Some(seq),
            capture_us: None,
        }
    }
}

/// Mono 48 kHz Opus decoder behind an adaptive jitter buffer.
///
/// `push` every received frame as it arrives; `pull_10ms` once per 10 ms
/// playout tick. The buffer aims for target = clamp(p95 arrival jitter over
/// 2 s + 10 ms, 10 ms, 60 ms) and never holds more than 120 ms:
/// - a missing frame inside a talkspurt is rebuilt from the next packet's FEC,
///   or concealed with PLC when the next packet is not buffered yet;
/// - frames missing before a packet flagged [`MIC_FLAG_TALKSPURT_START`] are a
///   DTX pause and play as silence, shortened toward the target;
/// - when the buffer runs dry, up to 60 ms is extrapolated without consuming a
///   frame (the stall becomes buffering), then the output goes silent and the
///   buffer refills to its target;
/// - above target + 20 ms, one silent or PLC frame per pull is dropped.
pub struct VoiceDecoder {
    decoder: Decoder,
    phase: Phase,
    /// `frame_seq` of `slots[0]`.
    next_seq: u32,
    /// `next_seq` unwrapped to a continuous count, for the jitter estimator.
    next_index: i64,
    /// One entry per frame from `next_seq` on; the last entry always holds a packet.
    slots: VecDeque<Option<Packet>>,
    jitter: JitterEstimator,
    expand_run: u8,
    far_behind_run: u8,
    /// The previous output frame came straight from the decoder and no audio
    /// was skipped since.
    continuous: bool,
    last_sample: f32,
    loss: LossWindow,
    stats: VoiceStats,
}

impl VoiceDecoder {
    pub fn new() -> Result<Self, opus::Error> {
        Ok(Self {
            decoder: Decoder::new(SAMPLE_RATE, Channels::Mono)?,
            phase: Phase::Idle,
            next_seq: 0,
            next_index: 0,
            slots: VecDeque::with_capacity(MAX_BUFFER_FRAMES + 1),
            jitter: JitterEstimator::new(),
            expand_run: 0,
            far_behind_run: 0,
            continuous: false,
            last_sample: 0.0,
            loss: LossWindow::default(),
            stats: VoiceStats::default(),
        })
    }

    /// Buffers one received frame. `arrival_us` is the receiver's monotonic
    /// clock; `capture_us` is only reported back through [`VoiceStats`].
    pub fn push(
        &mut self,
        frame_seq: u32,
        flags: u8,
        capture_us: u64,
        opus: Vec<u8>,
        arrival_us: u64,
    ) -> PushOutcome {
        if !is_single_10ms_packet(&opus) {
            bump(&mut self.stats.invalid_packets);
            return PushOutcome::Invalid;
        }
        let packet = Packet {
            flags,
            capture_us,
            opus,
        };
        if self.phase == Phase::Idle {
            self.restart(frame_seq, 0, packet);
            self.jitter.record(arrival_us, 0);
            return PushOutcome::Accepted;
        }
        let offset = frame_seq.wrapping_sub(self.next_seq) as i32;
        if offset < 0 {
            if offset < -(MAX_BUFFER_FRAMES as i32) {
                self.far_behind_run += 1;
                if packet.starts_talkspurt() || self.far_behind_run >= RESYNC_AFTER_FAR_BEHIND {
                    // A new timeline, not late packets: the viewer turned its
                    // mic off and on, so a new encoder counts from 0 again.
                    self.jitter.clear();
                    self.restart(frame_seq, 0, packet);
                    self.jitter.record(arrival_us, 0);
                    return PushOutcome::Accepted;
                }
            }
            self.jitter
                .record(arrival_us, self.next_index + i64::from(offset));
            bump(&mut self.stats.late_packets);
            return PushOutcome::Late;
        }
        self.far_behind_run = 0;
        let offset = offset as usize;
        let index = self.next_index + offset as i64;
        self.jitter.record(arrival_us, index);
        let buffered = self.slots.len();
        if offset >= buffered + MAX_BUFFER_FRAMES {
            // Nothing buffered within 120 ms of this packet: a long DTX pause
            // or a long outage. Start over from it instead of concealing the gap.
            if !packet.starts_talkspurt() {
                self.loss.record_lost(offset - buffered);
            }
            self.restart(frame_seq, index, packet);
            return PushOutcome::Accepted;
        }
        if offset < buffered {
            if self.slots[offset].is_some() {
                bump(&mut self.stats.late_packets);
                return PushOutcome::Duplicate;
            }
            self.slots[offset] = Some(packet);
        } else {
            self.slots.resize_with(offset, || None);
            self.slots.push_back(Some(packet));
        }
        while self.slots.len() > MAX_BUFFER_FRAMES {
            if self.pop_slot().flatten().is_some() {
                bump(&mut self.stats.dropped_frames);
                self.continuous = false;
            }
        }
        PushOutcome::Accepted
    }

    /// The next 10 ms of audio; always exactly one frame.
    pub fn pull_10ms(&mut self) -> [f32; FRAME_SAMPLES] {
        let mut out = [0.0; FRAME_SAMPLES];
        let played = self.produce(&mut out);
        if played.kind == FrameKind::Silence {
            ramp_from(&mut out, self.last_sample);
            self.continuous = false;
        } else {
            if !self.continuous {
                ramp_from(&mut out, self.last_sample);
            }
            self.continuous = true;
        }
        self.last_sample = out[FRAME_SAMPLES - 1];
        if let (Some(seq), Some(capture_us)) = (played.seq, played.capture_us) {
            self.stats.last_frame_seq = seq;
            self.stats.last_capture_us = capture_us;
        }
        self.stats.last_pull = played.kind;
        self.stats.last_pull_seq = played.seq;
        out
    }

    pub fn stats(&self) -> VoiceStats {
        VoiceStats {
            loss_permille: self.loss.permille(),
            buffered_ms: (self.slots.len() * 10) as u16,
            target_ms: self.jitter.target_ms(),
            ..self.stats
        }
    }

    fn produce(&mut self, out: &mut [f32; FRAME_SAMPLES]) -> Played {
        match self.phase {
            Phase::Idle => return Played::SILENCE,
            Phase::Prefetch if self.slots.len() < self.jitter.target_frames() => {
                return Played::SILENCE;
            }
            Phase::Prefetch | Phase::Playing => self.phase = Phase::Playing,
        }
        if self.slots.is_empty() {
            if self.expand_run < MAX_EXPAND_FRAMES {
                self.expand_run += 1;
                conceal(&mut self.decoder, out);
                bump(&mut self.stats.expand_frames);
                return Played {
                    kind: FrameKind::Expand,
                    ..Played::SILENCE
                };
            }
            self.phase = Phase::Prefetch;
            return Played::SILENCE;
        }
        self.expand_run = 0;
        let catch_up = self.slots.len() > self.jitter.target_frames() + CATCH_UP_MARGIN_FRAMES;
        let played = self.play_slot(out);
        let droppable = match played.kind {
            FrameKind::Plc => true,
            FrameKind::Decoded => rms(out) < SILENT_RMS,
            _ => false,
        };
        if catch_up && droppable {
            bump(&mut self.stats.dropped_frames);
            self.continuous = false;
            out.fill(0.0);
            return self.play_slot(out);
        }
        played
    }

    /// Plays `slots[0]`, which must exist.
    fn play_slot(&mut self, out: &mut [f32; FRAME_SAMPLES]) -> Played {
        let seq = self.next_seq;
        let Some(front) = self.pop_slot() else {
            return Played::SILENCE;
        };
        if let Some(packet) = front {
            return if decode(&mut self.decoder, &packet.opus, out, false) {
                self.loss.record(false);
                Played {
                    capture_us: Some(packet.capture_us),
                    ..Played::slot(FrameKind::Decoded, seq)
                }
            } else {
                bump(&mut self.stats.invalid_packets);
                self.conceal_lost(out, seq)
            };
        }
        // The last slot always holds a packet, so a later one exists.
        let Some((distance, next)) = self
            .slots
            .iter()
            .enumerate()
            .find_map(|(i, slot)| slot.as_ref().map(|packet| (i, packet)))
        else {
            return self.conceal_lost(out, seq);
        };
        if next.starts_talkspurt() {
            let target = self.jitter.target_frames();
            while self.slots.len() > target && matches!(self.slots.front(), Some(None)) {
                self.pop_slot();
            }
            return Played::SILENCE;
        }
        if distance == 0 && decode(&mut self.decoder, &next.opus, out, true) {
            bump(&mut self.stats.fec_frames);
            self.loss.record(true);
            return Played::slot(FrameKind::Fec, seq);
        }
        self.conceal_lost(out, seq)
    }

    fn conceal_lost(&mut self, out: &mut [f32; FRAME_SAMPLES], seq: u32) -> Played {
        conceal(&mut self.decoder, out);
        bump(&mut self.stats.plc_frames);
        self.loss.record(true);
        Played::slot(FrameKind::Plc, seq)
    }

    fn pop_slot(&mut self) -> Option<Option<Packet>> {
        let front = self.slots.pop_front()?;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_index += 1;
        Some(front)
    }

    fn restart(&mut self, frame_seq: u32, index: i64, packet: Packet) {
        for _ in self.slots.drain(..).flatten() {
            bump(&mut self.stats.dropped_frames);
        }
        self.next_seq = frame_seq;
        self.next_index = index;
        self.slots.push_back(Some(packet));
        self.phase = Phase::Prefetch;
        self.continuous = false;
        self.far_behind_run = 0;
    }
}

#[derive(Default)]
struct LossWindow {
    lost_flags: VecDeque<bool>,
    lost: usize,
}

impl LossWindow {
    fn record(&mut self, lost: bool) {
        if self.lost_flags.len() == LOSS_WINDOW && self.lost_flags.pop_front() == Some(true) {
            self.lost -= 1;
        }
        self.lost_flags.push_back(lost);
        self.lost += usize::from(lost);
    }

    fn record_lost(&mut self, frames: usize) {
        for _ in 0..frames.min(LOSS_WINDOW) {
            self.record(true);
        }
    }

    fn permille(&self) -> u16 {
        if self.lost_flags.is_empty() {
            return 0;
        }
        (self.lost * 1000 / self.lost_flags.len()) as u16
    }
}

fn is_single_10ms_packet(packet: &[u8]) -> bool {
    (1..=MAX_OPUS_BYTES).contains(&packet.len())
        && matches!(opus::packet::get_nb_samples(packet, SAMPLE_RATE), Ok(n) if n == FRAME_SAMPLES)
}

/// Decodes one frame (or, with `fec`, the previous frame from the packet's
/// FEC data); false when libopus rejects the packet.
fn decode(decoder: &mut Decoder, packet: &[u8], out: &mut [f32; FRAME_SAMPLES], fec: bool) -> bool {
    matches!(decoder.decode_float(packet, out, fec), Ok(n) if n == FRAME_SAMPLES)
}

/// libopus PLC: an empty packet asks the decoder to extrapolate one frame.
fn conceal(decoder: &mut Decoder, out: &mut [f32; FRAME_SAMPLES]) {
    if !matches!(decoder.decode_float(&[], out, false), Ok(n) if n == FRAME_SAMPLES) {
        out.fill(0.0);
    }
}

/// Bends the start of `out` from `from` onto its own waveform over
/// `SPLICE_RAMP` samples, so a splice never produces a step (a click).
fn ramp_from(out: &mut [f32; FRAME_SAMPLES], from: f32) {
    let step = from - out[0];
    if step == 0.0 {
        return;
    }
    for (i, sample) in out[..SPLICE_RAMP].iter_mut().enumerate() {
        *sample += step * (1.0 - i as f32 / SPLICE_RAMP as f32);
    }
}

fn rms(frame: &[f32; FRAME_SAMPLES]) -> f32 {
    (frame.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32).sqrt()
}

fn bump(counter: &mut u32) {
    *counter = counter.saturating_add(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loss_window_forgets_after_two_seconds() {
        let mut window = LossWindow::default();
        window.record_lost(20);
        for _ in 0..180 {
            window.record(false);
        }
        assert_eq!(window.permille(), 100);
        for _ in 0..20 {
            window.record(false);
        }
        assert_eq!(window.permille(), 0);
    }

    #[test]
    fn splice_ramp_removes_the_step_and_rejoins_the_waveform() {
        let mut frame = [0.5; FRAME_SAMPLES];
        ramp_from(&mut frame, 0.0);
        assert_eq!(frame[0], 0.0);
        assert!(frame
            .windows(2)
            .all(|pair| (pair[1] - pair[0]).abs() < 0.01));
        assert!(frame[SPLICE_RAMP..].iter().all(|&s| s == 0.5));
    }

    #[test]
    fn packets_must_hold_exactly_one_10ms_frame() {
        let mut encoder =
            opus::Encoder::new(SAMPLE_RATE, Channels::Mono, opus::Application::Voip).unwrap();
        let mut buf = [0u8; MAX_OPUS_BYTES];
        let len = encoder
            .encode_float(&[0.1; FRAME_SAMPLES], &mut buf)
            .unwrap();
        assert!(is_single_10ms_packet(&buf[..len]));
        let len = encoder.encode_float(&[0.1; 960], &mut buf).unwrap();
        assert!(!is_single_10ms_packet(&buf[..len]), "20 ms frame accepted");
        assert!(!is_single_10ms_packet(&[]));
        assert!(
            !is_single_10ms_packet(&[0x03]),
            "code-3 packet without a frame count"
        );
        assert!(!is_single_10ms_packet(&[0u8; MAX_OPUS_BYTES + 1]));
    }
}
