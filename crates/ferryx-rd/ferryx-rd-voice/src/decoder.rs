//! Host side: adaptive jitter buffer, FEC/PLC and catch-up for one guest.
use std::collections::VecDeque;

use opus::{Channels, Decoder};

use crate::jitter::JitterEstimator;
use crate::{FRAME_SAMPLES, MAX_OPUS_BYTES, MIC_FLAG_TALKSPURT_START, SAMPLE_RATE};

/// Hard cap on buffered audio (120 ms); the oldest frames are dropped first.
const MAX_BUFFER_FRAMES: usize = 12;
/// Catch-up starts once the buffer holds more than target + 20 ms.
const CATCH_UP_MARGIN_FRAMES: usize = 2;
/// Pulls (2 s) the buffer must stay above its target, never once dipping to it,
/// before that standing excess is treated as latency to shed. A link that needs
/// the depth drains it within that time.
const STANDING_EXCESS_PULLS: u16 = 200;
/// Frames the decoder may extrapolate while the buffer is empty before the
/// output goes silent and the buffer refills to its target.
const MAX_EXPAND_FRAMES: u16 = 6;
/// Opus DTX sends a keepalive frame at least every 400 ms. A dry buffer that
/// follows silence and outlasts this many ticks is an outage, not a DTX pause.
const DTX_KEEPALIVE_GAP_FRAMES: u16 = 50;
/// A decoded frame quieter than this RMS (about -50 dBFS) is silence: catch-up
/// may drop it without an audible cut.
const SILENT_RMS: f32 = 0.003_16;
/// Pulls (200 ms) after playout starts or resumes, or a talkspurt begins, in
/// which no received frame is dropped for being quiet: a soft onset (a breathy
/// vowel, h, f, s) is as quiet as silence.
const ONSET_HOLD_PULLS: u16 = 20;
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
    /// The buffer ran dry while playing: the decoder extrapolated 10 ms
    /// without consuming a `frame_seq`, adding 10 ms of buffering. Whether the
    /// packet is late, lost or the talker paused is not known yet.
    Expand,
}

/// A snapshot for the host's `MicStats` and diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VoiceStats {
    /// Lost frames per 1000 over the last 2 s of playout ticks. FEC and PLC
    /// frames are lost, and so are frames skipped by the 120 ms cap or a
    /// restart; DTX pauses are not. While the buffer is dry after speech (or
    /// for longer than a DTX keepalive gap) every tick counts as lost, until
    /// the next packet shows which frames were really lost, late or a pause.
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
    starts_talkspurt: bool,
}

impl Played {
    const SILENCE: Self = Self {
        kind: FrameKind::Silence,
        seq: None,
        capture_us: None,
        starts_talkspurt: false,
    };

    fn slot(kind: FrameKind, seq: u32) -> Self {
        Self {
            kind,
            seq: Some(seq),
            capture_us: None,
            starts_talkspurt: false,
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
/// - above target + 20 ms, or above the target for 2 s without a dip, one silent
///   or PLC frame per pull is dropped.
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
    /// Consecutive pulls that found the buffer empty.
    dry_run: u16,
    /// Consecutive playing pulls that found more than the target buffered.
    excess_run: u16,
    /// Pulls left in which received frames are kept whatever their level.
    onset_hold: u16,
    /// The last frame decoded from a packet carried sound, not silence.
    talking: bool,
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
            dry_run: 0,
            excess_run: 0,
            onset_hold: 0,
            talking: false,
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
                    self.loss.resolve();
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
            self.loss.resolve();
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
        self.loss.resolve();
        while self.slots.len() > MAX_BUFFER_FRAMES {
            self.discard_front();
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
        if self.phase == Phase::Idle {
            return Played::SILENCE;
        }
        if self.slots.is_empty() {
            return self.ride_out_dry_buffer(out);
        }
        if self.phase == Phase::Prefetch {
            if self.slots.len() < self.jitter.target_frames() {
                return Played::SILENCE;
            }
            self.phase = Phase::Playing;
        }
        self.dry_run = 0;
        self.collapse_pause();
        let target = self.jitter.target_frames();
        self.excess_run = if self.slots.len() > target {
            self.excess_run.saturating_add(1)
        } else {
            0
        };
        let catch_up = self.slots.len() > target + CATCH_UP_MARGIN_FRAMES
            || self.excess_run >= STANDING_EXCESS_PULLS;
        let mut played = self.play_slot(out);
        // `last_pull` is still the previous pull's.
        let onset = played.kind == FrameKind::Decoded
            && (played.starts_talkspurt || self.stats.last_pull != FrameKind::Decoded);
        self.onset_hold = if onset {
            ONSET_HOLD_PULLS
        } else {
            self.onset_hold.saturating_sub(1)
        };
        let droppable = match played.kind {
            FrameKind::Plc => true,
            FrameKind::Decoded => self.onset_hold == 0 && rms(out) < SILENT_RMS,
            _ => false,
        };
        if catch_up && droppable {
            bump(&mut self.stats.dropped_frames);
            self.continuous = false;
            out.fill(0.0);
            played = self.play_slot(out);
        }
        if matches!(played.kind, FrameKind::Decoded | FrameKind::Fec) {
            self.talking = rms(out) >= SILENT_RMS;
        }
        played
    }

    /// On a clean link a talkspurt needs no margin beyond the target, so the
    /// unsent ticks of the pause before it are skipped down to the depth a
    /// prefetch leaves. Elsewhere the pause keeps one tick more, which is what
    /// covers a late or lost packet. Runs before catch-up is judged: those
    /// ticks are not backlog.
    fn collapse_pause(&mut self) {
        if !matches!(self.slots.front(), Some(None))
            || !first_packet(&self.slots).is_some_and(|(_, next)| next.starts_talkspurt())
        {
            return;
        }
        // The history scan, last: it only runs when there is a pause to skip.
        if self.loss.permille() > 0 || !self.jitter.is_clean() {
            return;
        }
        let target = self.jitter.target_frames();
        while self.slots.len() >= target && matches!(self.slots.front(), Some(None)) {
            self.pop_slot();
            // Audio was skipped: ramp into what follows.
            self.continuous = false;
        }
    }

    /// The buffer is empty: the link stalled or is losing frames, or the
    /// guest's encoder is in a DTX pause.
    fn ride_out_dry_buffer(&mut self, out: &mut [f32; FRAME_SAMPLES]) -> Played {
        self.dry_run = self.dry_run.saturating_add(1);
        if self.talking || self.dry_run > DTX_KEEPALIVE_GAP_FRAMES {
            self.loss.record_unresolved();
        }
        if self.phase == Phase::Playing && self.dry_run <= MAX_EXPAND_FRAMES {
            conceal(&mut self.decoder, out);
            bump(&mut self.stats.expand_frames);
            return Played {
                kind: FrameKind::Expand,
                ..Played::SILENCE
            };
        }
        self.phase = Phase::Prefetch;
        Played::SILENCE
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
                    starts_talkspurt: packet.starts_talkspurt(),
                    ..Played::slot(FrameKind::Decoded, seq)
                }
            } else {
                bump(&mut self.stats.invalid_packets);
                self.conceal_lost(out, seq)
            };
        }
        // The last slot always holds a packet, so a later one exists.
        let Some((distance, next)) = first_packet(&self.slots) else {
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

    /// Skips `slots[0]` without playing it: a buffered packet counts as
    /// dropped, a missing one as lost unless it was a DTX tick.
    fn discard_front(&mut self) {
        match self.pop_slot() {
            Some(Some(_)) => {
                bump(&mut self.stats.dropped_frames);
                self.continuous = false;
            }
            Some(None) if !self.front_gap_is_dtx() => self.loss.record(true),
            _ => {}
        }
    }

    /// The missing frames at the front of the buffer were DTX ticks, not
    /// losses: the packet after them starts a talkspurt.
    fn front_gap_is_dtx(&self) -> bool {
        first_packet(&self.slots).is_some_and(|(_, next)| next.starts_talkspurt())
    }

    fn restart(&mut self, frame_seq: u32, index: i64, packet: Packet) {
        while !self.slots.is_empty() {
            self.discard_front();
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
    /// Trailing entries recorded while the buffer was dry, before the next
    /// packet showed what the gap was.
    unresolved: usize,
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

    fn record_unresolved(&mut self) {
        self.record(true);
        self.unresolved += 1;
    }

    /// A packet arrived: withdraw the dry-buffer entries, which the frame
    /// accounting of that packet's gap replaces.
    fn resolve(&mut self) {
        for _ in 0..self.unresolved.min(self.lost_flags.len()) {
            if self.lost_flags.pop_back() == Some(true) {
                self.lost -= 1;
            }
        }
        self.unresolved = 0;
    }

    fn permille(&self) -> u16 {
        if self.lost_flags.is_empty() {
            return 0;
        }
        (self.lost * 1000 / self.lost_flags.len()) as u16
    }
}

fn first_packet(slots: &VecDeque<Option<Packet>>) -> Option<(usize, &Packet)> {
    slots
        .iter()
        .enumerate()
        .find_map(|(i, slot)| slot.as_ref().map(|packet| (i, packet)))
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
    use crate::FRAME_US;

    /// `n` consecutive 10 ms packets of a 300 Hz tone.
    fn packets(n: usize, amplitude: f32) -> Vec<Vec<u8>> {
        let mut encoder =
            opus::Encoder::new(SAMPLE_RATE, Channels::Mono, opus::Application::Voip).unwrap();
        (0..n)
            .map(|frame| {
                let pcm: [f32; FRAME_SAMPLES] = std::array::from_fn(|i| {
                    let t = (frame * FRAME_SAMPLES + i) as f32 / SAMPLE_RATE as f32;
                    amplitude * (std::f32::consts::TAU * 300.0 * t).sin()
                });
                encoder.encode_vec_float(&pcm, MAX_OPUS_BYTES).unwrap()
            })
            .collect()
    }

    /// A decoder that has played frames 0 and 1 of `packets`.
    fn playing(packets: &[Vec<u8>]) -> VoiceDecoder {
        let mut decoder = VoiceDecoder::new().unwrap();
        for seq in 0..2u32 {
            let packet = packets[seq as usize].clone();
            let outcome = decoder.push(seq, 0, 0, packet, u64::from(seq) * FRAME_US);
            assert_eq!(outcome, PushOutcome::Accepted);
            decoder.pull_10ms();
            assert_eq!(decoder.stats().last_pull, FrameKind::Decoded);
        }
        assert_eq!(decoder.stats().loss_permille, 0);
        decoder
    }

    #[test]
    fn missing_frames_skipped_by_the_cap_count_as_lost() {
        let tone = packets(16, 0.2);
        let mut decoder = playing(&tone);
        decoder.push(4, 0, 0, tone[4].clone(), 40_000);
        decoder.push(15, 0, 0, tone[15].clone(), 150_000);
        let stats = decoder.stats();
        // Frames 0 and 1 played, 2 and 3 never arrived and fell off the cap.
        assert_eq!(stats.loss_permille, 500);
        assert_eq!((stats.dropped_frames, stats.buffered_ms), (0, 120));
    }

    #[test]
    fn missing_frames_discarded_by_a_restart_count_as_lost() {
        let tone = packets(5, 0.2);
        let mut decoder = playing(&tone);
        decoder.push(4, 0, 0, tone[4].clone(), 40_000);
        let flags = MIC_FLAG_TALKSPURT_START;
        decoder.push(40, flags, 0, tone[0].clone(), 400_000);
        let stats = decoder.stats();
        // 2 and 3 lost; 4 arrived and is dropped, not lost; 5..40 is a DTX gap.
        assert_eq!(stats.loss_permille, 500);
        assert_eq!(stats.dropped_frames, 1);
    }

    #[test]
    fn dtx_ticks_skipped_by_the_cap_or_a_restart_are_not_lost() {
        let tone = packets(16, 0.2);
        let flags = MIC_FLAG_TALKSPURT_START;
        let mut capped = playing(&tone);
        capped.push(4, flags, 0, tone[4].clone(), 40_000);
        capped.push(15, 0, 0, tone[15].clone(), 150_000);
        assert_eq!(capped.stats().loss_permille, 0);
        let mut restarted = playing(&tone);
        restarted.push(4, flags, 0, tone[4].clone(), 40_000);
        restarted.push(40, flags, 0, tone[0].clone(), 400_000);
        assert_eq!(restarted.stats().loss_permille, 0);
    }

    #[test]
    fn a_stall_while_talking_counts_as_loss_until_the_late_packet_lands() {
        let tone = packets(3, 0.2);
        let mut decoder = playing(&tone);
        decoder.pull_10ms();
        assert_eq!(decoder.stats().last_pull, FrameKind::Expand);
        assert_eq!(decoder.stats().loss_permille, 333);
        decoder.push(2, 0, 0, tone[2].clone(), 30_000);
        assert_eq!(decoder.stats().loss_permille, 0, "late is not lost");
        decoder.pull_10ms();
        assert_eq!(decoder.stats().last_pull_seq, Some(2));
        assert_eq!(decoder.stats().loss_permille, 0);
    }

    #[test]
    fn a_dry_buffer_after_silence_counts_only_past_a_dtx_keepalive_gap() {
        let silence = packets(3, 0.0);
        let mut decoder = playing(&silence);
        for _ in 0..DTX_KEEPALIVE_GAP_FRAMES {
            decoder.pull_10ms();
        }
        assert_eq!(decoder.stats().loss_permille, 0);
        decoder.pull_10ms();
        assert_eq!(decoder.stats().loss_permille, 333);
        decoder.push(2, 0, 0, silence[2].clone(), 600_000);
        assert_eq!(decoder.stats().loss_permille, 0);
    }

    /// Plays `pulls` ticks of silence with one frame arriving per tick, `ahead`
    /// frames past the playout position; returns the decoder's statistics.
    fn steady_silence(ahead: u32, pulls: u32, dip_every: Option<u32>) -> VoiceStats {
        let silence = packets((pulls + ahead) as usize + 2, 0.0);
        let mut decoder = playing(&silence);
        let mut next = 2;
        let mut send = |decoder: &mut VoiceDecoder| {
            let at = u64::from(next) * FRAME_US;
            decoder.push(next, 0, 0, silence[next as usize].clone(), at);
            next += 1;
        };
        for _ in 0..ahead {
            send(&mut decoder);
        }
        for tick in 0..pulls {
            // A tick with no arrival lets the buffer drain to its target.
            let dips = dip_every.is_some_and(|every| tick % every >= every - ahead);
            if !dips {
                send(&mut decoder);
            }
            decoder.pull_10ms();
            if dip_every.is_some_and(|every| tick % every == every - 1) {
                for _ in 0..ahead {
                    send(&mut decoder);
                }
            }
        }
        decoder.stats()
    }

    #[test]
    fn excess_that_stands_above_the_target_is_shed_on_silence() {
        // One frame per tick on time keeps the target at one frame; two more
        // stay queued, inside the catch-up margin.
        assert_eq!(steady_silence(2, 100, None).dropped_frames, 0);
        let settled = steady_silence(2, 400, None);
        assert_eq!((settled.dropped_frames, settled.buffered_ms), (2, 0));
    }

    #[test]
    fn excess_the_link_drains_is_kept() {
        assert_eq!(steady_silence(2, 600, Some(150)).dropped_frames, 0);
    }

    /// A quiet tone at `dbfs` RMS, or the loud one for the talk before it.
    fn level(dbfs: f32) -> f32 {
        std::f32::consts::SQRT_2 * 10f32.powf(dbfs / 20.0)
    }

    /// Delivers `(tick, seq, flags, late_us)` in order, pulls once per tick and
    /// returns the seqs played from their own packets.
    fn play_schedule(sent: &[(u32, u32, u8, u64)], quiet: f32, quiet_from: u32) -> Vec<u32> {
        let frames = sent.iter().map(|s| s.1 as usize + 1).max().unwrap();
        let (loud, soft) = (packets(frames, 0.2), packets(frames, quiet));
        let mut decoder = VoiceDecoder::new().unwrap();
        let mut played = Vec::new();
        for tick in 0..sent.last().unwrap().0 + 40 {
            for &(_, seq, flags, late) in sent.iter().filter(|s| s.0 == tick) {
                let from = if seq < quiet_from { &loud } else { &soft };
                let at = u64::from(tick) * FRAME_US + late;
                decoder.push(seq, flags, 0, from[seq as usize].clone(), at);
            }
            decoder.pull_10ms();
            let stats = decoder.stats();
            if stats.last_pull == FrameKind::Decoded {
                played.extend(stats.last_pull_seq);
            }
        }
        played
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Onset {
        Even,
        LostFirst,
        Reordered,
        Burst,
    }

    #[test]
    fn a_quiet_talkspurt_plays_every_received_frame_once_in_order() {
        use Onset::*;
        for dbfs in [-60.0, -52.0, -45.0, -30.0] {
            for gap in [3u32, 8, 11, 30, 80] {
                // Uneven arrivals raise the target.
                for jitter in [0u64, 300, 14_000] {
                    for onset in [Even, LostFirst, Reordered, Burst] {
                        let late = |seq: u32| u64::from(seq % 2) * jitter;
                        let mut sent: Vec<_> =
                            (0..20).map(|seq| (seq, seq, 0, late(seq))).collect();
                        let first = 20 + gap;
                        for n in 0..30 {
                            let seq = first + n;
                            let flags = if n == 0 { MIC_FLAG_TALKSPURT_START } else { 0 };
                            // A burst: the first five frames arrive together.
                            let tick = if onset == Burst && n < 5 {
                                first + 4
                            } else {
                                seq
                            };
                            sent.push((tick, seq, flags, late(seq)));
                        }
                        if onset == Reordered {
                            sent.swap(21, 22);
                            (sent[21].0, sent[22].0) = (first + 2, first + 2);
                        }
                        if onset == LostFirst {
                            sent.remove(20);
                        }
                        let mut expected: Vec<u32> = sent.iter().map(|s| s.1).collect();
                        expected.sort_unstable();
                        let mut played = play_schedule(&sent, level(dbfs), 20);
                        // The talk before the pause is not under test.
                        played.retain(|&seq| seq >= 20 && seq < first + 20);
                        expected.retain(|&seq| seq >= 20 && seq < first + 20);
                        assert_eq!(
                            played, expected,
                            "{dbfs} dBFS gap {gap} jitter {jitter} {onset:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_first_talkspurt_after_unmute_keeps_its_quiet_onset() {
        for dbfs in [-60.0, -45.0, -30.0] {
            // The same encoder count after a long mute, or a new one from 0.
            for first in [500u32, 0] {
                let mut sent: Vec<_> = (100..120).map(|seq| (seq - 100, seq, 0, 0)).collect();
                for n in 0..30 {
                    let flags = if n == 0 { MIC_FLAG_TALKSPURT_START } else { 0 };
                    sent.push((200 + n, first + n, flags, 0));
                }
                let played =
                    play_schedule(&sent, level(dbfs), if first == 0 { 100 } else { first });
                let after: Vec<u32> = played.into_iter().skip(20).take(20).collect();
                assert_eq!(
                    after,
                    (first..first + 20).collect::<Vec<_>>(),
                    "{dbfs} {first}"
                );
            }
        }
    }

    /// The arrivals a link must have delivered on time to count as clean.
    const HISTORY: u32 = 2_000;

    /// Plays `frames` frames, then returns the decoder. Every other one is
    /// `uneven_us` late, and frame `hiccup` is 40 ms late.
    fn played(
        tone: &[Vec<u8>],
        frames: u32,
        uneven_us: u64,
        hiccup: Option<u32>,
    ) -> VoiceDecoder {
        let mut decoder = VoiceDecoder::new().unwrap();
        for seq in 0..frames {
            let late = if hiccup == Some(seq) {
                40_000
            } else {
                u64::from(seq % 2) * uneven_us
            };
            let at = u64::from(seq) * FRAME_US + late;
            decoder.push(seq, 0, 0, tone[seq as usize].clone(), at);
            decoder.pull_10ms();
        }
        decoder
    }

    /// A history long enough to count as clean.
    fn settled(tone: &[Vec<u8>], uneven_us: u64) -> VoiceDecoder {
        played(tone, HISTORY, uneven_us, None)
    }

    /// Frame `frames + 3` starts a talkspurt and arrives before the pull that
    /// follows the last one, so unsent ticks are buffered ahead of it.
    fn resume_after(
        decoder: &mut VoiceDecoder,
        tone: &[Vec<u8>],
        frames: u32,
    ) -> [f32; FRAME_SAMPLES] {
        let seq = frames + 3;
        let flags = MIC_FLAG_TALKSPURT_START;
        let at = u64::from(seq) * FRAME_US;
        decoder.push(seq, flags, 0, tone[seq as usize].clone(), at);
        decoder.pull_10ms()
    }

    fn resume(decoder: &mut VoiceDecoder, tone: &[Vec<u8>]) -> [f32; FRAME_SAMPLES] {
        resume_after(decoder, tone, HISTORY)
    }

    /// The talkspurt waited a tick, with one unsent tick still ahead of it.
    fn assert_margin_kept(decoder: &VoiceDecoder) {
        let stats = decoder.stats();
        assert_eq!(
            (stats.last_pull, stats.buffered_ms),
            (FrameKind::Silence, 20)
        );
    }

    #[test]
    fn a_rare_hiccup_keeps_the_extra_frame_long_after_it() {
        let tone = packets(2_004, 0.2);
        // Five seconds of on-time audio since the hiccup: not yet clean.
        let mut decoder = played(&tone, HISTORY, 300, Some(1_500));
        resume(&mut decoder, &tone);
        assert_margin_kept(&decoder);
    }

    #[test]
    fn a_new_stream_is_not_clean_before_the_whole_history() {
        let tone = packets(2_003, 0.2);
        let mut decoder = played(&tone, HISTORY - 2, 300, None);
        resume_after(&mut decoder, &tone, HISTORY - 2);
        assert_margin_kept(&decoder);
    }

    #[test]
    fn a_quiet_onset_is_not_taken_for_backlog() {
        let tone = packets(2_004, 0.0025);
        let mut decoder = settled(&tone, 0);
        resume(&mut decoder, &tone);
        let stats = decoder.stats();
        assert_eq!(
            (stats.last_pull_seq, stats.dropped_frames),
            (Some(HISTORY + 3), 0)
        );
    }

    #[test]
    fn a_collapsed_pause_does_not_step() {
        let tone = packets(2_004, 0.2);
        let mut decoder = settled(&tone, 0);
        let last = decoder.last_sample;
        let out = resume(&mut decoder, &tone);
        assert_eq!(decoder.stats().last_pull_seq, Some(HISTORY + 3));
        assert_eq!(out[0], last);
    }

    #[test]
    fn a_jittery_link_keeps_the_extra_frame_after_a_pause() {
        let tone = packets(2_004, 0.2);
        let mut decoder = settled(&tone, 8_000);
        resume(&mut decoder, &tone);
        assert_margin_kept(&decoder);
    }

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
