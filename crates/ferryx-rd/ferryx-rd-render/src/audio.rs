use std::sync::{
    atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering},
    Arc, Mutex,
};

#[cfg(any(feature = "cpal-output", test))]
use std::{sync::atomic::AtomicI32, time::Instant};

#[cfg(any(feature = "cpal-output", test))]
use std::sync::mpsc::SyncSender;

#[cfg(feature = "cpal-output")]
use std::{
    sync::OnceLock,
    thread::{JoinHandle, Thread},
    time::Duration,
};

#[cfg(feature = "cpal-output")]
use crate::devices::Direction;
#[cfg(feature = "cpal-output")]
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    BufferSize, Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
    SupportedBufferSize, SupportedStreamConfigRange,
};
#[cfg(feature = "cpal-output")]
use rubato::{FastFixedIn, PolynomialDegree, Resampler};
#[cfg(feature = "voice-processing")]
use std::{ptr::null_mut, sync::atomic::AtomicPtr};
use thiserror::Error;

/// Wire PCM sample rate (little-endian f32 stereo).
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
/// Wire PCM channel count.
pub const AUDIO_CHANNELS: u16 = 2;
/// 100 ms of interleaved 48 kHz stereo PCM, measured in samples (not frames).
/// This is the hard safety bound on queued audio; steady-state occupancy is
/// held near [`AUDIO_TARGET_OCCUPANCY_FRAMES`] by the output renderer.
pub const AUDIO_QUEUE_CAPACITY: usize = AUDIO_SAMPLE_RATE as usize * AUDIO_CHANNELS as usize / 10;
/// Default steady-state queue occupancy (30 ms of wire frames) the drift
/// controller steers towards.
pub const AUDIO_TARGET_OCCUPANCY_FRAMES: usize = AUDIO_SAMPLE_RATE as usize * 30 / 1000;

/// Physical ring size in samples (power of two, much larger than the logical
/// capacity so a reader can always detect that a slot was recycled).
const RING_SLOTS: usize = 1 << 15;
const RING_MASK: u64 = RING_SLOTS as u64 - 1;
const _: () = assert!(RING_SLOTS >= AUDIO_QUEUE_CAPACITY * 2);

/// Maximum rate trim applied by the drift controller (1 %).
const MAX_DRIFT_ADJUSTMENT: f64 = 0.01;
/// Smoothing applied to the per-callback occupancy measurement.
const OCCUPANCY_SMOOTHING: f64 = 0.1;

/// Shared live PCM queue: a bounded lock-free ring (one producer at a time, one
/// real-time consumer). The consumer path never takes a lock; gain, mute and
/// counters are atomics. Overflow discards only the oldest complete stereo
/// frames. Inputs must be finite and frame-aligned; invalid input never changes
/// the queue (validation happens before the ring is touched).
#[derive(Debug, Clone)]
pub struct AudioQueue {
    inner: Arc<Ring>,
}

/// Aligns a field to a 64-byte cache line boundary to prevent false sharing
/// between producer and real-time consumer atomics.
#[repr(align(64))]
#[derive(Debug)]
struct CachePadded<T>(T);

impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Stack batch size (in stereo wire frames) for real-time ring draining.
const RENDER_BATCH_FRAMES: usize = 256;

#[derive(Debug)]
struct Ring {
    slots: Box<[AtomicU32]>,
    /// Sample index announced before slot writes begin (seqlock sequence).
    /// Padded onto its own cache line away from consumer-owned `read`.
    reserve: CachePadded<AtomicU64>,
    /// Sample index published after slot writes complete.
    write: AtomicU64,
    /// Samples below this index are logically discarded (overflow or clear).
    discard: AtomicU64,
    dropped_samples: AtomicU64,
    /// Serialises producers only; the consumer never touches it.
    producer: Mutex<()>,
    /// Next sample the consumer will read (separate 64-byte cache line).
    read: CachePadded<AtomicU64>,
    underrun_samples: AtomicU64,
    /// Control atomics (rarely written; isolated from hot producer/consumer lines).
    gain: CachePadded<AtomicU32>,
    muted: AtomicBool,
    /// Far-end tap handed to whichever renderer plays this queue.
    #[cfg(feature = "voice-processing")]
    tap: TapSlot,
}

impl Default for AudioQueue {
    fn default() -> Self {
        Self {
            inner: Arc::new(Ring {
                slots: (0..RING_SLOTS).map(|_| AtomicU32::new(0)).collect(),
                reserve: CachePadded(AtomicU64::new(0)),
                write: AtomicU64::new(0),
                discard: AtomicU64::new(0),
                dropped_samples: AtomicU64::new(0),
                producer: Mutex::new(()),
                read: CachePadded(AtomicU64::new(0)),
                underrun_samples: AtomicU64::new(0),
                gain: CachePadded(AtomicU32::new(1.0f32.to_bits())),
                muted: AtomicBool::new(false),
                #[cfg(feature = "voice-processing")]
                tap: TapSlot::default(),
            }),
        }
    }
}

impl Ring {
    fn queued(&self) -> u64 {
        let write = self.write.load(Ordering::Acquire);
        let start = self
            .read
            .load(Ordering::Acquire)
            .max(self.discard.load(Ordering::Acquire));
        write.saturating_sub(start)
    }

    fn gain(&self) -> f32 {
        if self.muted.load(Ordering::Relaxed) {
            0.0
        } else {
            f32::from_bits(self.gain.load(Ordering::Relaxed))
        }
    }

    /// Pop one wire frame, applying volume/mute. Wait-free for the consumer
    /// except for a retry when the producer recycled the slot being read.
    #[allow(dead_code)]
    fn pop_frame(&self) -> Option<[f32; 2]> {
        loop {
            let write = self.write.load(Ordering::Acquire);
            let read = self
                .read
                .load(Ordering::Relaxed)
                .max(self.discard.load(Ordering::Acquire));
            if write.saturating_sub(read) < 2 {
                return None;
            }
            let left = self.slots[(read & RING_MASK) as usize].load(Ordering::Relaxed);
            let right = self.slots[((read + 1) & RING_MASK) as usize].load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if self.reserve.load(Ordering::Relaxed).saturating_sub(read) > RING_SLOTS as u64 {
                // Slot may have been recycled mid-read; discard has moved past
                // `read`, so the retry makes progress.
                continue;
            }
            self.read.store(read + 2, Ordering::Release);
            let gain = self.gain();
            return Some([f32::from_bits(left) * gain, f32::from_bits(right) * gain]);
        }
    }

    /// Pop up to `out.len()` wire frames in one batched Acquire/Release
    /// transaction, applying volume/mute once per batch. Wait-free for the
    /// consumer except for a retry when the producer recycled any slot in the
    /// batch mid-read.
    fn pop_frames(&self, out: &mut [[f32; 2]]) -> usize {
        if out.is_empty() {
            return 0;
        }
        loop {
            let write = self.write.load(Ordering::Acquire);
            let read = self
                .read
                .load(Ordering::Relaxed)
                .max(self.discard.load(Ordering::Acquire));
            let avail_frames = (write.saturating_sub(read) / 2) as usize;
            if avail_frames == 0 {
                return 0;
            }
            let count = avail_frames.min(out.len());
            let gain = self.gain();
            for (i, dst) in out[..count].iter_mut().enumerate() {
                let idx = read + (i as u64) * 2;
                let left = self.slots[(idx & RING_MASK) as usize].load(Ordering::Relaxed);
                let right = self.slots[((idx + 1) & RING_MASK) as usize].load(Ordering::Relaxed);
                *dst = [f32::from_bits(left) * gain, f32::from_bits(right) * gain];
            }
            fence(Ordering::Acquire);
            if self.reserve.load(Ordering::Relaxed).saturating_sub(read) > RING_SLOTS as u64 {
                // At least one slot in `[read, read + count * 2)` may have been
                // recycled mid-read; `discard` has moved past `read`, so the
                // retry makes progress.
                continue;
            }
            self.read
                .store(read + (count as u64) * 2, Ordering::Release);
            return count;
        }
    }

    fn append(&self, samples: impl ExactSizeIterator<Item = f32>) -> Result<(), AudioError> {
        let _producer = self.producer.lock().map_err(|_| AudioError::Poisoned)?;
        let skip = samples.len().saturating_sub(AUDIO_QUEUE_CAPACITY);
        let retained = (samples.len() - skip) as u64;
        let write = self.write.load(Ordering::Relaxed);
        let new_write = write + retained;
        let bound = new_write.saturating_sub(AUDIO_QUEUE_CAPACITY as u64);
        let live_start = self
            .read
            .load(Ordering::Acquire)
            .max(self.discard.load(Ordering::Acquire));
        let dropped = bound.saturating_sub(live_start) + skip as u64;
        if dropped > 0 {
            self.dropped_samples.fetch_add(dropped, Ordering::Relaxed);
        }
        self.discard.fetch_max(bound, Ordering::AcqRel);
        self.reserve.store(new_write, Ordering::Relaxed);
        fence(Ordering::Release);
        for (offset, sample) in samples.skip(skip).enumerate() {
            self.slots[((write + offset as u64) & RING_MASK) as usize]
                .store(sample.to_bits(), Ordering::Relaxed);
        }
        self.write.store(new_write, Ordering::Release);
        Ok(())
    }
}

impl AudioQueue {
    /// Enqueue little-endian f32 stereo PCM, validating the entire input first.
    pub fn push_pcm_bytes(&self, bytes: &[u8]) -> Result<(), AudioError> {
        if bytes.len() % (std::mem::size_of::<f32>() * AUDIO_CHANNELS as usize) != 0 {
            return Err(AudioError::MisalignedPcm(bytes.len()));
        }
        let samples = bytes
            .chunks_exact(4)
            .map(|sample| f32::from_le_bytes(sample.try_into().expect("four-byte chunk")));
        if samples.clone().any(|sample| !sample.is_finite()) {
            return Err(AudioError::NonFinitePcm);
        }
        // Immutable bytes allow a validation pass followed by copying only the
        // newest bounded tail straight into the ring.
        self.inner.append(samples)
    }

    pub fn push_samples(&self, samples: impl IntoIterator<Item = f32>) -> Result<(), AudioError> {
        // Stage at most 100 ms, outside the ring. Every input sample is
        // validated (invalid input never changes the queue), but once staging
        // is full each new sample overwrites the oldest slot in place; a single
        // rotation afterwards restores newest-wins order.
        let mut input = samples.into_iter();
        let (lower, upper) = input.size_hint();
        let initial_cap = if lower > 0 {
            lower.min(AUDIO_QUEUE_CAPACITY)
        } else {
            upper.unwrap_or(0).min(AUDIO_QUEUE_CAPACITY)
        };
        let mut pending: Vec<f32> = Vec::with_capacity(initial_cap);
        let mut ring = 0usize;
        let mut overflowed = false;
        let mut staged_dropped = 0u64;
        while let Some(left) = input.next() {
            let right = input.next().ok_or(AudioError::MisalignedSamples)?;
            if !left.is_finite() || !right.is_finite() {
                return Err(AudioError::NonFinitePcm);
            }
            if pending.len() < AUDIO_QUEUE_CAPACITY {
                pending.push(left);
                pending.push(right);
            } else {
                pending[ring] = left;
                ring = (ring + 1) % AUDIO_QUEUE_CAPACITY;
                pending[ring] = right;
                ring = (ring + 1) % AUDIO_QUEUE_CAPACITY;
                overflowed = true;
                staged_dropped += AUDIO_CHANNELS as u64;
            }
        }
        if overflowed {
            pending.rotate_left(ring);
        }
        self.inner.append(pending.into_iter())?;
        if staged_dropped > 0 {
            self.inner
                .dropped_samples
                .fetch_add(staged_dropped, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Cumulative output slots rendered without queued PCM (underruns).
    pub fn underrun_samples(&self) -> Result<u64, AudioError> {
        Ok(self.inner.underrun_samples.load(Ordering::Relaxed))
    }

    /// Cumulative samples discarded by overflow (oldest-first).
    pub fn dropped_samples(&self) -> u64 {
        self.inner.dropped_samples.load(Ordering::Relaxed)
    }

    pub fn queued_samples(&self) -> Result<usize, AudioError> {
        Ok(self.inner.queued() as usize)
    }

    /// Discard buffered PCM across all clones, preserving volume and mute.
    /// Producers must be stopped separately before session teardown.
    pub fn clear(&self) -> Result<(), AudioError> {
        let write = self.inner.write.load(Ordering::Acquire);
        self.inner.discard.fetch_max(write, Ordering::AcqRel);
        Ok(())
    }

    /// Set a finite linear gain in 0..=1. Invalid values leave the gain unchanged.
    pub fn set_volume(&self, volume: f32) -> Result<(), AudioError> {
        if !volume.is_finite() || !(0.0..=1.0).contains(&volume) {
            return Err(AudioError::InvalidVolume(volume));
        }
        self.inner.gain.store(volume.to_bits(), Ordering::Relaxed);
        Ok(())
    }

    pub fn set_muted(&self, muted: bool) -> Result<(), AudioError> {
        self.inner.muted.store(muted, Ordering::Relaxed);
        Ok(())
    }

    /// Fill complete stereo frames, zero-filling underrun. Mute still consumes PCM.
    /// Returns samples consumed; underrun slots are counted in
    /// [`AudioQueue::underrun_samples`]. An odd-sized output is rejected
    /// without mutation.
    pub fn drain_into(&self, output: &mut [f32]) -> Result<usize, AudioError> {
        if output.len() % AUDIO_CHANNELS as usize != 0 {
            return Err(AudioError::MisalignedSamples);
        }
        let mut consumed = 0usize;
        let mut batch = [[0.0f32; 2]; RENDER_BATCH_FRAMES];
        let mut offset = 0usize;
        let total_frames = output.len() / AUDIO_CHANNELS as usize;
        while offset < total_frames {
            let want = (total_frames - offset).min(batch.len());
            let popped = self.inner.pop_frames(&mut batch[..want]);
            for (i, &[left, right]) in batch[..popped].iter().enumerate() {
                let base = (offset + i) * AUDIO_CHANNELS as usize;
                output[base] = left;
                output[base + 1] = right;
            }
            consumed += popped * AUDIO_CHANNELS as usize;
            offset += popped;
            if popped < want {
                let remaining_samples = (total_frames - offset) * AUDIO_CHANNELS as usize;
                output[offset * AUDIO_CHANNELS as usize..].fill(0.0);
                self.inner
                    .underrun_samples
                    .fetch_add(remaining_samples as u64, Ordering::Relaxed);
                break;
            }
        }
        Ok(consumed)
    }

    fn queued_frames(&self) -> usize {
        self.inner.queued() as usize / AUDIO_CHANNELS as usize
    }

    fn record_underrun(&self, slots: u64) {
        if slots > 0 {
            self.inner
                .underrun_samples
                .fetch_add(slots, Ordering::Relaxed);
        }
    }
}

/// Far-end tap ring: mono samples at the output rate (~2.7 s at 48 kHz, enough to hold what plays
/// while a microphone opens).
#[cfg(feature = "voice-processing")]
pub(crate) const TAP_RING_SAMPLES: usize = 1 << 17;

/// State the renderer holding the tap shares with the tap's reader.
#[cfg(feature = "voice-processing")]
#[derive(Debug, Default)]
struct TapShared {
    /// Bumped by every renderer (output stream) that takes the tap.
    generation: AtomicU32,
    /// Output rate of that renderer, stored before `generation` is bumped.
    sample_rate: AtomicU32,
    /// Device callback-to-playback latency in microseconds; 0 = unknown.
    playback_latency_us: AtomicU32,
    /// Rendered samples lost because the reader fell behind.
    dropped_samples: AtomicU64,
}

#[cfg(feature = "voice-processing")]
#[derive(Debug)]
struct TapProducer {
    producer: rtrb::Producer<f32>,
    shared: Arc<TapShared>,
}

/// Hand-over slots between the tap's reader and the renderer. The renderer
/// takes `pending` and parks every tap it lets go of in `retired`, so the
/// real-time thread never frees memory; the next attach (or the queue's drop)
/// frees both.
#[cfg(feature = "voice-processing")]
#[derive(Debug, Default)]
struct TapSlot {
    pending: AtomicPtr<TapProducer>,
    retired: AtomicPtr<TapProducer>,
}

#[cfg(feature = "voice-processing")]
impl TapSlot {
    fn take(slot: &AtomicPtr<TapProducer>) -> Option<Box<TapProducer>> {
        let raw = slot.swap(null_mut(), Ordering::AcqRel);
        // SAFETY: the slots only ever hold pointers from `Box::into_raw`, and
        // the swap made this caller their only owner.
        (!raw.is_null()).then(|| unsafe { Box::from_raw(raw) })
    }

    /// Store `tap` in an empty slot, or give it back if the slot is occupied.
    fn park(slot: &AtomicPtr<TapProducer>, tap: Box<TapProducer>) -> Result<(), Box<TapProducer>> {
        let raw = Box::into_raw(tap);
        slot.compare_exchange(null_mut(), raw, Ordering::AcqRel, Ordering::Relaxed)
            .map(|_| ())
            // SAFETY: the exchange failed, so `raw` was never published.
            .map_err(|_| unsafe { Box::from_raw(raw) })
    }
}

#[cfg(feature = "voice-processing")]
impl Drop for TapSlot {
    fn drop(&mut self) {
        drop(Self::take(&self.pending));
        drop(Self::take(&self.retired));
    }
}

/// What [`FarEndTap::read`] found.
#[cfg(feature = "voice-processing")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TapRead {
    /// Samples of the current output stream, possibly none, were appended.
    Samples,
    /// Another output stream (the first one, or a device switch) feeds the tap from now on, at
    /// `sample_rate`; whatever a previous stream left queued was discarded.
    StreamChanged { sample_rate: u32 },
    /// The renderer had to drop samples because the reader fell behind. The
    /// stale backlog in front of the gap was discarded too, so what follows is
    /// current playback again; the reader realigns from here.
    Gap,
}

/// Reader half of the far-end tap: what the renderer of an [`AudioQueue`]
/// played, after volume and mute, downmixed to mono at the output rate,
/// silence included.
#[cfg(feature = "voice-processing")]
#[derive(Debug)]
pub(crate) struct FarEndTap {
    consumer: rtrb::Consumer<f32>,
    shared: Arc<TapShared>,
    generation: u32,
    seen_dropped_samples: u64,
}

#[cfg(feature = "voice-processing")]
impl FarEndTap {
    /// Append everything played since the last read to `out`.
    pub(crate) fn read(&mut self, out: &mut Vec<f32>) -> TapRead {
        let generation = self.shared.generation.load(Ordering::Acquire);
        if generation != self.generation {
            // Everything the previous stream pushed happened before the new
            // one bumped the generation, so it is all queued now. The first stream
            // has none before it: what it played so far stays.
            if (self.generation, generation) != (0, 1) {
                self.discard_queued();
            }
            self.generation = generation;
            return TapRead::StreamChanged {
                sample_rate: self.shared.sample_rate.load(Ordering::Relaxed),
            };
        }
        let dropped = self.shared.dropped_samples.load(Ordering::Relaxed);
        if dropped != self.seen_dropped_samples {
            self.seen_dropped_samples = dropped;
            self.discard_queued();
            return TapRead::Gap;
        }
        let available = self.consumer.slots();
        if available > 0 {
            let start = out.len();
            let chunk = self
                .consumer
                .read_chunk(available)
                .expect("the only consumer can read every slot slots() reported");
            let (first, second) = chunk.as_slices();
            out.extend_from_slice(first);
            out.extend_from_slice(second);
            chunk.commit_all();
            if self.shared.generation.load(Ordering::Acquire) != generation {
                // A new stream took over while reading: these samples may
                // be its own, at another rate. The next read reports it.
                out.truncate(start);
            }
        }
        TapRead::Samples
    }

    /// Latest callback-to-playback latency of the output device, if known.
    pub(crate) fn playback_latency(&self) -> Option<Duration> {
        let micros = self.shared.playback_latency_us.load(Ordering::Relaxed);
        (micros > 0).then(|| Duration::from_micros(u64::from(micros)))
    }

    pub(crate) fn dropped_samples(&self) -> u64 {
        self.shared.dropped_samples.load(Ordering::Relaxed)
    }

    fn discard_queued(&mut self) {
        let queued = self.consumer.slots();
        if queued > 0 {
            self.consumer
                .read_chunk(queued)
                .expect("the only consumer can read every slot slots() reported")
                .commit_all();
        }
    }
}

#[cfg(feature = "voice-processing")]
impl AudioQueue {
    /// Attach a new far-end tap, replacing any earlier one. The renderer that
    /// plays this queue, now or after an output device switch, feeds it.
    pub(crate) fn attach_far_end_tap(&self) -> FarEndTap {
        let slot = &self.inner.tap;
        drop(TapSlot::take(&slot.retired));
        let (producer, consumer) = rtrb::RingBuffer::new(TAP_RING_SAMPLES);
        let shared = Arc::new(TapShared::default());
        let tap = Box::new(TapProducer {
            producer,
            shared: shared.clone(),
        });
        let previous = slot.pending.swap(Box::into_raw(tap), Ordering::AcqRel);
        if !previous.is_null() {
            // SAFETY: a tap no renderer took yet; the swap transferred it here.
            drop(unsafe { Box::from_raw(previous) });
        }
        FarEndTap {
            consumer,
            shared,
            generation: 0,
            seen_dropped_samples: 0,
        }
    }
}

/// Per-render accounting returned by [`AudioRenderer::render`].
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct RenderStats {
    /// Wire samples removed from the queue.
    pub consumed_samples: usize,
    /// Output slots filled with silence because the queue was empty.
    pub underrun_samples: usize,
    /// Current drift correction applied to the resampling ratio, in ppm
    /// (positive = consuming wire audio faster than nominal).
    pub drift_ppm: i32,
}

/// Converts wire PCM (48 kHz stereo f32) to an arbitrary output rate and
/// channel count, steering queue occupancy towards a target by trimming the
/// resampling ratio (linear interpolation). Volume/mute are applied by the
/// queue before this conversion. Intended to live inside the device callback:
/// it never locks or allocates.
#[derive(Debug)]
pub struct AudioRenderer {
    queue: AudioQueue,
    channels: usize,
    nominal_step: f64,
    target_frames: f64,
    current: [f32; 2],
    next: [f32; 2],
    have_current: bool,
    have_next: bool,
    phase: f64,
    primed: bool,
    smoothed_occupancy: f64,
    adjustment: f64,
    #[cfg(feature = "voice-processing")]
    output_sample_rate: u32,
    /// Latest device callback-to-playback latency; 0 = unknown.
    #[cfg(feature = "voice-processing")]
    playback_latency_us: u32,
    /// The far-end tap while this renderer feeds it.
    #[cfg(feature = "voice-processing")]
    tap: Option<Box<TapProducer>>,
}

impl AudioRenderer {
    pub fn new(queue: AudioQueue, output_sample_rate: u32, output_channels: u16) -> Self {
        Self {
            queue,
            channels: usize::from(output_channels.max(1)),
            nominal_step: f64::from(AUDIO_SAMPLE_RATE) / f64::from(output_sample_rate.max(1)),
            target_frames: AUDIO_TARGET_OCCUPANCY_FRAMES as f64,
            current: [0.0; 2],
            next: [0.0; 2],
            have_current: false,
            have_next: false,
            phase: 0.0,
            primed: false,
            smoothed_occupancy: 0.0,
            adjustment: 0.0,
            #[cfg(feature = "voice-processing")]
            output_sample_rate,
            #[cfg(feature = "voice-processing")]
            playback_latency_us: 0,
            #[cfg(feature = "voice-processing")]
            tap: None,
        }
    }

    /// Override the drift controller target (wire frames). `0` disables drift
    /// correction, leaving only the nominal rate conversion.
    pub fn with_target_occupancy_frames(mut self, frames: usize) -> Self {
        self.target_frames = frames as f64;
        self
    }

    fn update_drift(&mut self) {
        if self.target_frames <= 0.0 {
            self.adjustment = 0.0;
            return;
        }
        let occupancy = self.queue.queued_frames() as f64;
        if !self.primed {
            // Correct only once the stream has built up; starved/starting
            // streams just play what arrives.
            if occupancy >= self.target_frames / 2.0 {
                self.primed = true;
                self.smoothed_occupancy = occupancy;
            }
            self.adjustment = 0.0;
            return;
        }
        self.smoothed_occupancy += OCCUPANCY_SMOOTHING * (occupancy - self.smoothed_occupancy);
        let error = self.smoothed_occupancy - self.target_frames;
        let dead_band = self.target_frames / 2.0;
        self.adjustment = if error.abs() <= dead_band {
            0.0
        } else {
            ((error - dead_band * error.signum()) / self.target_frames * MAX_DRIFT_ADJUSTMENT)
                .clamp(-MAX_DRIFT_ADJUSTMENT, MAX_DRIFT_ADJUSTMENT)
        };
    }

    fn write_frame(frame: [f32; 2], out: &mut [f32]) {
        match out.len() {
            1 => out[0] = (frame[0] + frame[1]) * 0.5,
            _ => {
                out[0] = frame[0];
                out[1] = frame[1];
                out[2..].fill(0.0);
            }
        }
    }

    /// Fill `output` (interleaved, `output_channels` wide; a trailing partial
    /// frame is zeroed) and report consumption.
    pub fn render(&mut self, output: &mut [f32]) -> RenderStats {
        #[cfg(feature = "voice-processing")]
        self.poll_tap();
        self.update_drift();
        let step = self.nominal_step * (1.0 + self.adjustment);
        let mut consumed = 0usize;
        let mut underrun_frames = 0usize;
        let mut frames = output.chunks_exact_mut(self.channels);
        let batch_want = |rem_after: usize, phase: f64, have_next: bool| -> usize {
            if phase == 0.0 && step == 1.0 && !have_next {
                rem_after + 1
            } else {
                1 + (((rem_after as f64) * step).floor() as usize).saturating_sub(2)
            }
        };
        {
            let mut batch = RingBatch::new(&self.queue.inner);
            while let Some(out) = frames.next() {
                let rem_after = frames.len();
                if !self.have_current {
                    let want = batch_want(rem_after, self.phase, self.have_next);
                    match batch.next_frame(want, &mut consumed) {
                        Some(frame) => {
                            self.current = frame;
                            self.have_current = true;
                        }
                        None => {
                            out.fill(0.0);
                            underrun_frames += 1;
                            self.primed = false;
                            continue;
                        }
                    }
                }
                let frame = if self.phase == 0.0 {
                    self.current
                } else {
                    if !self.have_next {
                        let want = batch_want(rem_after, self.phase, false);
                        match batch.next_frame(want, &mut consumed) {
                            Some(frame) => {
                                self.next = frame;
                                self.have_next = true;
                            }
                            None => {
                                out.fill(0.0);
                                underrun_frames += 1;
                                self.primed = false;
                                continue;
                            }
                        }
                    }
                    let t = self.phase as f32;
                    [
                        self.current[0] + (self.next[0] - self.current[0]) * t,
                        self.current[1] + (self.next[1] - self.current[1]) * t,
                    ]
                };
                Self::write_frame(frame, out);
                self.phase += step;
                while self.phase >= 1.0 {
                    self.phase -= 1.0;
                    if self.have_next {
                        self.current = self.next;
                        self.have_next = false;
                    } else {
                        let want = batch_want(rem_after, self.phase, false);
                        if let Some(frame) = batch.next_frame(want, &mut consumed) {
                            self.current = frame;
                        } else {
                            self.have_current = false;
                            self.phase = 0.0;
                            break;
                        }
                    }
                }
            }
            debug_assert_eq!(batch.pos, batch.len);
        }
        frames.into_remainder().fill(0.0);
        #[cfg(feature = "voice-processing")]
        self.feed_tap(output);
        let underrun_samples = underrun_frames * self.channels;
        self.queue.record_underrun(underrun_samples as u64);
        RenderStats {
            consumed_samples: consumed,
            underrun_samples,
            drift_ppm: (self.adjustment * 1e6).round() as i32,
        }
    }
}

/// Stack-allocated batch cursor over [`Ring::pop_frames`] for real-time audio callbacks.
struct RingBatch<'a> {
    ring: &'a Ring,
    buf: [[f32; 2]; RENDER_BATCH_FRAMES],
    pos: usize,
    len: usize,
}

impl<'a> RingBatch<'a> {
    fn new(ring: &'a Ring) -> Self {
        Self {
            ring,
            buf: [[0.0; 2]; RENDER_BATCH_FRAMES],
            pos: 0,
            len: 0,
        }
    }

    #[inline]
    fn next_frame(&mut self, want: usize, consumed: &mut usize) -> Option<[f32; 2]> {
        if self.pos == self.len {
            let req = want.clamp(1, RENDER_BATCH_FRAMES);
            self.len = self.ring.pop_frames(&mut self.buf[..req]);
            self.pos = 0;
            if self.len == 0 {
                return None;
            }
        }
        let frame = self.buf[self.pos];
        self.pos += 1;
        *consumed += AUDIO_CHANNELS as usize;
        Some(frame)
    }
}

/// The far-end tap side of the renderer. Runs inside the device callback, so
/// it never locks, allocates or frees.
#[cfg(feature = "voice-processing")]
impl AudioRenderer {
    /// Callback-to-playback latency reported by the device, forwarded to the
    /// tap as part of the echo canceller's delay hint.
    pub(crate) fn note_playback_latency(&mut self, latency: Duration) {
        self.playback_latency_us = micros_u32(latency);
        if let Some(tap) = &self.tap {
            tap.shared
                .playback_latency_us
                .store(self.playback_latency_us, Ordering::Relaxed);
        }
    }

    /// Adopt a newly attached tap and let go of one whose reader is gone.
    fn poll_tap(&mut self) {
        if self
            .tap
            .as_ref()
            .is_some_and(|tap| tap.producer.is_abandoned())
            && !self.retire_tap()
        {
            return;
        }
        if self
            .queue
            .inner
            .tap
            .pending
            .load(Ordering::Relaxed)
            .is_null()
            || !self.retire_tap()
        {
            return;
        }
        if let Some(tap) = TapSlot::take(&self.queue.inner.tap.pending) {
            tap.shared
                .sample_rate
                .store(self.output_sample_rate, Ordering::Relaxed);
            // The previous stream's latency says nothing about this one.
            tap.shared
                .playback_latency_us
                .store(self.playback_latency_us, Ordering::Relaxed);
            tap.shared.generation.fetch_add(1, Ordering::Release);
            self.tap = Some(tap);
        }
    }

    /// Park the held tap for freeing off this thread; false while the
    /// parking slot is still occupied (retried on the next callback).
    fn retire_tap(&mut self) -> bool {
        let Some(tap) = self.tap.take() else {
            return true;
        };
        match TapSlot::park(&self.queue.inner.tap.retired, tap) {
            Ok(()) => true,
            Err(tap) => {
                self.tap = Some(tap);
                false
            }
        }
    }

    /// Mirror the frames just written to the device, as mono.
    fn feed_tap(&mut self, output: &[f32]) {
        let channels = self.channels;
        let Some(tap) = self.tap.as_mut() else {
            return;
        };
        let frames = output.len() / channels;
        let fit = frames.min(tap.producer.slots());
        if fit < frames {
            tap.shared
                .dropped_samples
                .fetch_add((frames - fit) as u64, Ordering::Relaxed);
        }
        if fit == 0 {
            return;
        }
        let speakers = channels.min(2);
        tap.producer
            .write_chunk_uninit(fit)
            .expect("slots() reported room for the chunk")
            .fill_from_iter(
                output
                    .chunks_exact(channels)
                    .map(|frame| frame[..speakers].iter().sum::<f32>() / speakers as f32),
            );
    }
}

#[cfg(feature = "voice-processing")]
impl Drop for AudioRenderer {
    /// Hand a live tap back to the queue, so the stream that replaces this one
    /// (an output device switch) keeps feeding it.
    fn drop(&mut self) {
        if let Some(tap) = self.tap.take() {
            if !tap.producer.is_abandoned() {
                if let Err(superseded) = TapSlot::park(&self.queue.inner.tap.pending, tap) {
                    // A newer tap is already waiting for the next renderer.
                    drop(superseded);
                }
            }
        }
    }
}

/// Device callback scratch, in whole frames: a longer callback is converted in
/// chunks, so the real-time thread never allocates.
#[cfg(feature = "cpal-output")]
const CALLBACK_SCRATCH_FRAMES: usize = 4096;

#[cfg(feature = "cpal-output")]
fn micros_u32(duration: Duration) -> u32 {
    u32::try_from(duration.as_micros()).unwrap_or(u32::MAX)
}

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("no default audio output device")]
    NoOutputDevice,
    #[cfg(feature = "cpal-output")]
    #[error("default output uses {0:?}, which the audio path cannot convert from f32")]
    UnsupportedSampleFormat(SampleFormat),
    #[error("output device offers no usable PCM output configuration")]
    UnsupportedOutputConfig,
    #[error("no default audio input device")]
    NoInputDevice,
    #[error("input device offers no usable PCM capture configuration")]
    UnsupportedInputConfig,
    #[error("microphone access was denied by the operating system")]
    PermissionDenied,
    #[error("PCM byte count {0} is not aligned to stereo f32 frames (8 bytes)")]
    MisalignedPcm(usize),
    #[error("sample count is not aligned to stereo frames")]
    MisalignedSamples,
    #[error("PCM contains a non-finite sample")]
    NonFinitePcm,
    #[error("volume must be finite and in 0..=1, got {0}")]
    InvalidVolume(f32),
    #[error("audio queue lock was poisoned")]
    Poisoned,
    #[error("audio device error: {0}")]
    Device(String),
    #[cfg(feature = "voice-processing")]
    #[error("voice processing failed: {0}")]
    VoiceProcessing(String),
}

/// An enumerated device handle, not a name-based identifier. Keep this handle for
/// selection: names may collide, and enumeration indices are not persistent IDs.
#[cfg(feature = "cpal-output")]
#[derive(Clone)]
pub struct AudioOutputDevice {
    device: Device,
}

#[cfg(feature = "cpal-output")]
impl AudioOutputDevice {
    pub fn name(&self) -> Result<String, AudioError> {
        crate::devices::name(&self.device)
    }

    /// True when the device offers any configuration the output path can
    /// convert to (any channel count, rate and common sample format).
    pub fn supports_pcm(&self) -> Result<bool, AudioError> {
        Ok(self.output_plan()?.is_some())
    }

    fn output_plan(&self) -> Result<Option<StreamPlan>, AudioError> {
        Ok(select_output_plan(
            self.device
                .supported_output_configs()
                .map_err(|error| AudioError::Device(error.to_string()))?,
        ))
    }
}

/// Device configuration chosen for playback or capture.
#[cfg(feature = "cpal-output")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StreamPlan {
    channels: u16,
    sample_rate: u32,
    format: SampleFormat,
    /// Requested low-latency buffer in frames, when the device reports a range.
    buffer_frames: Option<u32>,
}

/// Preference rank of a convertible sample format (lower is better).
#[cfg(feature = "cpal-output")]
fn format_rank(format: SampleFormat) -> Option<u8> {
    match format {
        SampleFormat::F32 => Some(0),
        SampleFormat::I32 => Some(1),
        SampleFormat::I16 => Some(2),
        SampleFormat::F64 => Some(3),
        SampleFormat::U16 => Some(4),
        SampleFormat::U32 => Some(5),
        SampleFormat::I8 => Some(6),
        SampleFormat::U8 => Some(7),
        _ => None,
    }
}

/// Sort key for candidate configurations (lower is better).
#[cfg(feature = "cpal-output")]
type PlanKey = (bool, bool, u8, u16, u32);

/// Playback plan: exact 48 kHz first, then stereo (see [`select_stream_plan`]).
#[cfg(feature = "cpal-output")]
fn select_output_plan(
    ranges: impl IntoIterator<Item = SupportedStreamConfigRange>,
) -> Option<StreamPlan> {
    select_stream_plan(ranges, AUDIO_CHANNELS)
}

/// Capture plan: exact 48 kHz first, then mono (see [`select_stream_plan`]).
#[cfg(feature = "cpal-output")]
fn select_input_plan(
    ranges: impl IntoIterator<Item = SupportedStreamConfigRange>,
) -> Option<StreamPlan> {
    select_stream_plan(ranges, 1)
}

/// Pick the best supported configuration: exact 48 kHz (no resampling) first,
/// then `preferred_channels`, then the preferred sample format, then fewest
/// channels, then the nearest rate. Requests a ~10 ms buffer when the device
/// reports a range.
#[cfg(feature = "cpal-output")]
fn select_stream_plan(
    ranges: impl IntoIterator<Item = SupportedStreamConfigRange>,
    preferred_channels: u16,
) -> Option<StreamPlan> {
    let mut best: Option<(PlanKey, StreamPlan)> = None;
    for range in ranges {
        let Some(rank) = format_rank(range.sample_format()) else {
            continue;
        };
        let (min, max) = (range.min_sample_rate(), range.max_sample_rate());
        let rate = AUDIO_SAMPLE_RATE.clamp(min, max);
        let key = (
            rate != AUDIO_SAMPLE_RATE,
            range.channels() != preferred_channels,
            rank,
            range.channels(),
            rate.abs_diff(AUDIO_SAMPLE_RATE),
        );
        if best.as_ref().map_or(true, |(current, _)| key < *current) {
            let buffer_frames = match range.buffer_size() {
                SupportedBufferSize::Range { min, max } => Some((rate / 100).clamp(*min, *max)),
                SupportedBufferSize::Unknown => None,
            };
            best = Some((
                key,
                StreamPlan {
                    channels: range.channels(),
                    sample_rate: rate,
                    format: range.sample_format(),
                    buffer_frames,
                },
            ));
        }
    }
    best.map(|(_, plan)| plan)
}

/// Best-effort notifications on a caller-owned bounded channel. A full or closed
/// channel never blocks playback; cumulative status/errors remain in `status()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioOutputEvent {
    Callback {
        consumed_samples: usize,
        total_consumed_samples: u64,
    },
    Error(String),
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AudioOutputStatus {
    pub callback_count: u64,
    pub consumed_samples: u64,
    pub underrun_samples: u64,
    pub error_count: u64,
    pub last_error: Option<String>,
    /// True once the device went away; the stream must be rebuilt. Some audio servers go away
    /// without this or any error, so a consumer also watches that `callback_count` moves.
    pub disconnected: bool,
    /// Negotiated device rate / channels (0 until a stream is configured).
    pub output_sample_rate: u32,
    pub output_channels: u16,
    /// Requested device buffer in frames (0 = device default).
    pub buffer_frames: u32,
    /// Mean/maximum time between device callbacks, microseconds.
    pub callback_interval_avg_us: u64,
    pub callback_interval_max_us: u64,
    /// Longest time spent rendering inside one callback, microseconds.
    pub callback_duration_max_us: u64,
    /// Wire samples currently queued.
    pub queue_occupancy_samples: u64,
    /// Samples discarded by queue overflow since start.
    pub dropped_samples: u64,
    /// Drift correction currently applied to the resampling ratio, ppm.
    pub drift_correction_ppm: i32,
    /// Latest device callback-to-playback latency, microseconds (0 = unknown).
    pub playback_latency_us: u32,
}

/// Whether a stream error means the device is gone, rather than a glitch the stream survives.
#[cfg(feature = "cpal-output")]
fn device_lost(error: &cpal::StreamError) -> bool {
    matches!(
        error,
        cpal::StreamError::DeviceNotAvailable | cpal::StreamError::StreamInvalidated
    )
}

/// Lock-free callback telemetry: everything the real-time callback writes is an
/// atomic. Only the (non-real-time) stream error path takes `last_error`.
#[cfg(any(feature = "cpal-output", test))]
struct CallbackState {
    epoch: Instant,
    last_callback_ns: AtomicU64,
    callback_count: AtomicU64,
    consumed_samples: AtomicU64,
    error_count: AtomicU64,
    disconnected: AtomicBool,
    interval_sum_us: AtomicU64,
    interval_max_us: AtomicU64,
    duration_max_us: AtomicU64,
    drift_ppm: AtomicI32,
    output_sample_rate: AtomicU32,
    output_channels: AtomicU32,
    buffer_frames: AtomicU32,
    playback_latency_us: AtomicU32,
    last_error: Mutex<Option<String>>,
    events: Option<SyncSender<AudioOutputEvent>>,
}

#[cfg(any(feature = "cpal-output", test))]
impl CallbackState {
    fn new(events: Option<SyncSender<AudioOutputEvent>>) -> Self {
        Self {
            epoch: Instant::now(),
            last_callback_ns: AtomicU64::new(0),
            callback_count: AtomicU64::new(0),
            consumed_samples: AtomicU64::new(0),
            error_count: AtomicU64::new(0),
            disconnected: AtomicBool::new(false),
            interval_sum_us: AtomicU64::new(0),
            interval_max_us: AtomicU64::new(0),
            duration_max_us: AtomicU64::new(0),
            drift_ppm: AtomicI32::new(0),
            output_sample_rate: AtomicU32::new(0),
            output_channels: AtomicU32::new(0),
            buffer_frames: AtomicU32::new(0),
            playback_latency_us: AtomicU32::new(0),
            last_error: Mutex::new(None),
            events,
        }
    }

    #[cfg(feature = "cpal-output")]
    fn record_playback_latency(&self, latency: Duration) {
        self.playback_latency_us
            .store(micros_u32(latency), Ordering::Relaxed);
    }

    fn notify(&self, event: AudioOutputEvent) {
        if let Some(events) = &self.events {
            // Lossy by contract: a stalled UI must not stall the audio callback.
            let _ = events.try_send(event);
        }
    }

    fn record_error(&self, error: String) {
        tracing::error!(%error, "CPAL output failed");
        self.error_count.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut last) = self.last_error.lock() {
            *last = Some(error.clone());
        }
        self.notify(AudioOutputEvent::Error(error));
    }

    #[cfg(feature = "cpal-output")]
    fn record_stream_error(&self, error: cpal::StreamError) {
        if device_lost(&error) {
            self.disconnected.store(true, Ordering::Relaxed);
        }
        self.record_error(error.to_string());
    }

    fn render(&self, renderer: &mut AudioRenderer, output: &mut [f32]) {
        let started = Instant::now();
        let now_ns = started.duration_since(self.epoch).as_nanos() as u64 + 1;
        let previous_ns = self.last_callback_ns.swap(now_ns, Ordering::Relaxed);
        if previous_ns != 0 {
            let interval_us = now_ns.saturating_sub(previous_ns) / 1_000;
            self.interval_sum_us
                .fetch_add(interval_us, Ordering::Relaxed);
            self.interval_max_us
                .fetch_max(interval_us, Ordering::Relaxed);
        }
        let stats = renderer.render(output);
        self.drift_ppm.store(stats.drift_ppm, Ordering::Relaxed);
        self.callback_count.fetch_add(1, Ordering::Relaxed);
        let total_consumed_samples = self
            .consumed_samples
            .fetch_add(stats.consumed_samples as u64, Ordering::Relaxed)
            + stats.consumed_samples as u64;
        self.duration_max_us
            .fetch_max(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        self.notify(AudioOutputEvent::Callback {
            consumed_samples: stats.consumed_samples,
            total_consumed_samples,
        });
    }

    fn snapshot(&self, queue: &AudioQueue) -> AudioOutputStatus {
        let callback_count = self.callback_count.load(Ordering::Relaxed);
        AudioOutputStatus {
            callback_count,
            consumed_samples: self.consumed_samples.load(Ordering::Relaxed),
            underrun_samples: queue.underrun_samples().unwrap_or(0),
            error_count: self.error_count.load(Ordering::Relaxed),
            last_error: self.last_error.lock().ok().and_then(|last| last.clone()),
            disconnected: self.disconnected.load(Ordering::Relaxed),
            output_sample_rate: self.output_sample_rate.load(Ordering::Relaxed),
            output_channels: self.output_channels.load(Ordering::Relaxed) as u16,
            buffer_frames: self.buffer_frames.load(Ordering::Relaxed),
            callback_interval_avg_us: self
                .interval_sum_us
                .load(Ordering::Relaxed)
                .checked_div(callback_count.saturating_sub(1))
                .unwrap_or(0),
            callback_interval_max_us: self.interval_max_us.load(Ordering::Relaxed),
            callback_duration_max_us: self.duration_max_us.load(Ordering::Relaxed),
            queue_occupancy_samples: queue.inner.queued(),
            dropped_samples: queue.dropped_samples(),
            drift_correction_ppm: self.drift_ppm.load(Ordering::Relaxed),
            playback_latency_us: self.playback_latency_us.load(Ordering::Relaxed),
        }
    }
}

/// Build a stream for one concrete device sample type; wire PCM is rendered to
/// f32 in the device layout/rate and converted per sample.
#[cfg(feature = "cpal-output")]
fn build_typed_stream<T>(
    device: &Device,
    config: &StreamConfig,
    queue: &AudioQueue,
    callbacks: &Arc<CallbackState>,
) -> Result<Stream, cpal::BuildStreamError>
where
    T: SizedSample + FromSample<f32>,
{
    let mut renderer = AudioRenderer::new(queue.clone(), config.sample_rate, config.channels);
    let mut scratch = vec![0.0f32; usize::from(config.channels) * CALLBACK_SCRATCH_FRAMES];
    let render_callbacks = callbacks.clone();
    let error_callbacks = callbacks.clone();
    device.build_output_stream(
        config,
        move |output: &mut [T], info: &cpal::OutputCallbackInfo| {
            let timestamp = info.timestamp();
            if let Some(latency) = timestamp.playback.duration_since(&timestamp.callback) {
                render_callbacks.record_playback_latency(latency);
                #[cfg(feature = "voice-processing")]
                renderer.note_playback_latency(latency);
            }
            for chunk in output.chunks_mut(scratch.len()) {
                let rendered = &mut scratch[..chunk.len()];
                render_callbacks.render(&mut renderer, rendered);
                for (destination, sample) in chunk.iter_mut().zip(rendered.iter()) {
                    *destination = T::from_sample(*sample);
                }
            }
        },
        move |error| error_callbacks.record_stream_error(error),
        None,
    )
}

#[cfg(feature = "cpal-output")]
fn build_stream(
    device: &Device,
    config: &StreamConfig,
    format: SampleFormat,
    queue: &AudioQueue,
    callbacks: &Arc<CallbackState>,
) -> Result<Stream, AudioError> {
    let built = match format {
        SampleFormat::F32 => build_typed_stream::<f32>(device, config, queue, callbacks),
        SampleFormat::I32 => build_typed_stream::<i32>(device, config, queue, callbacks),
        SampleFormat::I16 => build_typed_stream::<i16>(device, config, queue, callbacks),
        SampleFormat::F64 => build_typed_stream::<f64>(device, config, queue, callbacks),
        SampleFormat::U16 => build_typed_stream::<u16>(device, config, queue, callbacks),
        SampleFormat::U32 => build_typed_stream::<u32>(device, config, queue, callbacks),
        SampleFormat::I8 => build_typed_stream::<i8>(device, config, queue, callbacks),
        SampleFormat::U8 => build_typed_stream::<u8>(device, config, queue, callbacks),
        other => return Err(AudioError::UnsupportedSampleFormat(other)),
    };
    built.map_err(|error| AudioError::Device(error.to_string()))
}

/// Active CPAL output stream backed by [`AudioQueue`]. Wire PCM (48 kHz stereo
/// f32) is adapted to whatever channel layout, sample format and rate the
/// device supports. Drop stops/releases the stream before clearing buffered
/// PCM. Stop producers first, and use a fresh queue per session; clones remain
/// writable after drop.
#[cfg(feature = "cpal-output")]
pub struct CpalAudioOutput {
    queue: AudioQueue,
    stream: Option<Stream>,
    callbacks: Arc<CallbackState>,
}

#[cfg(feature = "cpal-output")]
impl CpalAudioOutput {
    pub fn output_devices() -> Result<Vec<AudioOutputDevice>, AudioError> {
        Ok(crate::devices::list(Direction::Output)?
            .into_iter()
            .map(|device| AudioOutputDevice { device })
            .collect())
    }

    pub fn default_output_device() -> Result<AudioOutputDevice, AudioError> {
        cpal::default_host()
            .default_output_device()
            .map(|device| AudioOutputDevice { device })
            .ok_or(AudioError::NoOutputDevice)
    }

    /// Compatibility entry point: start the current default output.
    pub fn start(queue: AudioQueue) -> Result<Self, AudioError> {
        Self::start_on_device(queue, None)
    }

    /// `None` selects the current default. An explicit device never silently falls back.
    pub fn start_on_device(
        queue: AudioQueue,
        device: Option<&AudioOutputDevice>,
    ) -> Result<Self, AudioError> {
        Self::start_inner(queue, device, None)
    }

    /// Construct the channel before calling this method so the first callback is
    /// observable. Stream errors are also retained by `status()` if events are lost.
    pub fn start_with_events(
        queue: AudioQueue,
        device: Option<&AudioOutputDevice>,
        events: SyncSender<AudioOutputEvent>,
    ) -> Result<Self, AudioError> {
        Self::start_inner(queue, device, Some(events))
    }

    fn start_inner(
        queue: AudioQueue,
        selected: Option<&AudioOutputDevice>,
        events: Option<SyncSender<AudioOutputEvent>>,
    ) -> Result<Self, AudioError> {
        activate_ios_audio_session()?;
        let device = match selected {
            Some(device) => device.clone(),
            None => Self::default_output_device()?,
        };
        let plan = device
            .output_plan()?
            .ok_or(AudioError::UnsupportedOutputConfig)?;
        let callbacks = Arc::new(CallbackState::new(events));
        let config_for = |buffer_size| StreamConfig {
            channels: plan.channels,
            sample_rate: plan.sample_rate,
            buffer_size,
        };
        // Prefer the negotiated low-latency buffer; devices that reject the
        // fixed size fall back to their default.
        let mut buffer_frames = plan.buffer_frames.unwrap_or(0);
        let stream = match plan.buffer_frames {
            Some(frames) => build_stream(
                &device.device,
                &config_for(BufferSize::Fixed(frames)),
                plan.format,
                &queue,
                &callbacks,
            )
            .or_else(|_| {
                buffer_frames = 0;
                build_stream(
                    &device.device,
                    &config_for(BufferSize::Default),
                    plan.format,
                    &queue,
                    &callbacks,
                )
            })?,
            None => build_stream(
                &device.device,
                &config_for(BufferSize::Default),
                plan.format,
                &queue,
                &callbacks,
            )?,
        };
        callbacks
            .output_sample_rate
            .store(plan.sample_rate, Ordering::Relaxed);
        callbacks
            .output_channels
            .store(u32::from(plan.channels), Ordering::Relaxed);
        callbacks
            .buffer_frames
            .store(buffer_frames, Ordering::Relaxed);
        // Own the stream before play: a start failure follows the same cleanup path.
        let output = Self {
            queue,
            stream: Some(stream),
            callbacks,
        };
        output
            .stream()
            .play()
            .map_err(|error| AudioError::Device(error.to_string()))?;
        Ok(output)
    }

    pub fn queue(&self) -> &AudioQueue {
        &self.queue
    }

    pub fn stream(&self) -> &Stream {
        self.stream
            .as_ref()
            .expect("stream exists until output is dropped")
    }

    /// Snapshot of cumulative counters; never blocks the audio callback.
    pub fn status(&self) -> Result<AudioOutputStatus, AudioError> {
        Ok(self.callbacks.snapshot(&self.queue))
    }

    pub fn clear(&self) -> Result<(), AudioError> {
        self.queue.clear()
    }
}

#[cfg(feature = "cpal-output")]
impl Drop for CpalAudioOutput {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            if let Err(error) = stream.pause() {
                self.callbacks.record_error(error.to_string());
            }
            drop(stream);
        }
        if let Err(error) = self.queue.clear() {
            self.callbacks.record_error(error.to_string());
        }
    }
}

/// Microphone capture frame: 10 ms of 48 kHz mono f32.
pub const MIC_FRAME_SAMPLES: usize = AUDIO_SAMPLE_RATE as usize / 100;

/// Receives every complete 10 ms microphone frame. It runs on the capture
/// worker thread, never inside the device callback.
pub trait AudioInputSink: Send + 'static {
    fn frame(&mut self, pcm: &[f32; MIC_FRAME_SAMPLES]);
}

impl<F> AudioInputSink for F
where
    F: FnMut(&[f32; MIC_FRAME_SAMPLES]) + Send + 'static,
{
    fn frame(&mut self, pcm: &[f32; MIC_FRAME_SAMPLES]) {
        self(pcm)
    }
}

/// Best-effort capture notifications on a caller-owned bounded channel. A full
/// or closed channel never blocks capture; the last error stays in `status()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioInputEvent {
    /// The device was removed or its stream invalidated. Capture has stopped;
    /// start a new input (same or another device) to resume.
    Disconnected(String),
    /// The operating system refused the microphone while the stream started or ran. Capture has
    /// stopped, and opening it again is refused as well until the user allows it.
    PermissionDenied(String),
    /// A stream error that does not end capture by itself. Some backends lose their device with
    /// only this, or with no event at all, so a consumer also watches that frames keep arriving.
    Error(String),
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AudioInputStatus {
    pub callback_count: u64,
    /// Device frames accepted into the capture ring.
    pub captured_frames: u64,
    /// Device frames discarded because the capture ring was full.
    pub dropped_frames: u64,
    /// Trailing samples of callbacks that were not a whole device frame.
    pub malformed_samples: u64,
    /// 10 ms mono frames handed to the sink.
    pub delivered_frames: u64,
    pub error_count: u64,
    pub last_error: Option<String>,
    /// True once the device went away; the stream must be rebuilt.
    pub disconnected: bool,
    /// Negotiated device rate / channels (0 until a stream is configured).
    pub input_sample_rate: u32,
    pub input_channels: u16,
    /// Requested device buffer in frames (0 = device default).
    pub buffer_frames: u32,
    /// Latest device capture-to-callback latency, microseconds (0 = unknown).
    pub capture_latency_us: u32,
}

/// Capture ring length: 200 ms of device audio.
#[cfg(feature = "cpal-output")]
const CAPTURE_RING_MS: usize = 200;
/// Upper bound on how long the framer sleeps when a device wake-up is missed.
#[cfg(feature = "cpal-output")]
const FRAMER_WAKE_TIMEOUT: Duration = Duration::from_millis(20);
/// How long a first-run macOS microphone prompt may stay unanswered.
#[cfg(all(feature = "cpal-output", target_os = "macos"))]
const MICROPHONE_PROMPT_TIMEOUT: Duration = Duration::from_secs(120);

/// Capture telemetry. The device callback only touches atomics; the error
/// path (not real-time) also takes `last_error`.
#[cfg(feature = "cpal-output")]
#[derive(Default)]
struct InputState {
    callback_count: AtomicU64,
    captured_frames: AtomicU64,
    dropped_frames: AtomicU64,
    malformed_samples: AtomicU64,
    delivered_frames: AtomicU64,
    error_count: AtomicU64,
    disconnected: AtomicBool,
    input_sample_rate: AtomicU32,
    input_channels: AtomicU32,
    buffer_frames: AtomicU32,
    capture_latency_us: AtomicU32,
    last_error: Mutex<Option<String>>,
    events: Option<SyncSender<AudioInputEvent>>,
}

#[cfg(feature = "cpal-output")]
impl InputState {
    fn record(&self, event: AudioInputEvent) {
        let (message, lost) = match &event {
            AudioInputEvent::Disconnected(message) => (message, true),
            AudioInputEvent::PermissionDenied(message) | AudioInputEvent::Error(message) => {
                (message, false)
            }
        };
        tracing::error!(error = %message, lost, "CPAL input failed");
        self.error_count.fetch_add(1, Ordering::Relaxed);
        if lost {
            self.disconnected.store(true, Ordering::Relaxed);
        }
        if let Ok(mut last) = self.last_error.lock() {
            *last = Some(message.clone());
        }
        if let Some(events) = &self.events {
            // Lossy by contract: a stalled UI must not stall capture.
            let _ = events.try_send(event);
        }
    }

    fn record_stream_error(&self, error: cpal::StreamError) {
        let message = error.to_string();
        self.record(match error {
            _ if device_lost(&error) => AudioInputEvent::Disconnected(message),
            _ if microphone_refused(&message) => AudioInputEvent::PermissionDenied(message),
            _ => AudioInputEvent::Error(message),
        });
    }

    fn snapshot(&self) -> AudioInputStatus {
        AudioInputStatus {
            callback_count: self.callback_count.load(Ordering::Relaxed),
            captured_frames: self.captured_frames.load(Ordering::Relaxed),
            dropped_frames: self.dropped_frames.load(Ordering::Relaxed),
            malformed_samples: self.malformed_samples.load(Ordering::Relaxed),
            delivered_frames: self.delivered_frames.load(Ordering::Relaxed),
            error_count: self.error_count.load(Ordering::Relaxed),
            last_error: self.last_error.lock().ok().and_then(|last| last.clone()),
            disconnected: self.disconnected.load(Ordering::Relaxed),
            input_sample_rate: self.input_sample_rate.load(Ordering::Relaxed),
            input_channels: self.input_channels.load(Ordering::Relaxed) as u16,
            buffer_frames: self.buffer_frames.load(Ordering::Relaxed),
            capture_latency_us: self.capture_latency_us.load(Ordering::Relaxed),
        }
    }
}

/// Real-time half of the capture pipeline: copies whole interleaved device
/// frames into the ring and wakes the framer. Never locks or allocates.
#[cfg(feature = "cpal-output")]
struct CaptureWriter {
    producer: rtrb::Producer<f32>,
    channels: usize,
    state: Arc<InputState>,
    framer: Arc<OnceLock<Thread>>,
}

#[cfg(feature = "cpal-output")]
impl CaptureWriter {
    fn note_capture_latency(&self, latency: Duration) {
        self.state
            .capture_latency_us
            .store(micros_u32(latency), Ordering::Relaxed);
    }

    fn write(&mut self, data: &[f32]) {
        let state = &self.state;
        state.callback_count.fetch_add(1, Ordering::Relaxed);
        // A trailing partial frame would shift every later channel; drop it.
        let partial = data.len() % self.channels;
        if partial != 0 {
            state
                .malformed_samples
                .fetch_add(partial as u64, Ordering::Relaxed);
        }
        let whole = &data[..data.len() - partial];
        if whole.is_empty() {
            return;
        }
        let room = self.producer.slots();
        let fit = whole.len().min(room - room % self.channels);
        let (pushed, _) = self.producer.push_partial_slice(&whole[..fit]);
        let pushed_frames = (pushed.len() / self.channels) as u64;
        let total_frames = (whole.len() / self.channels) as u64;
        state
            .captured_frames
            .fetch_add(pushed_frames, Ordering::Relaxed);
        if total_frames > pushed_frames {
            state
                .dropped_frames
                .fetch_add(total_frames - pushed_frames, Ordering::Relaxed);
        }
        if pushed_frames > 0 {
            if let Some(framer) = self.framer.get() {
                framer.unpark();
            }
        }
    }
}

/// Device-rate mono to 48 kHz conversion (cubic), off the real-time thread.
/// Used for the microphone and for the echo canceller's far-end reference.
#[cfg(feature = "cpal-output")]
pub(crate) struct MonoTo48k {
    resampler: Option<FastFixedIn<f32>>,
    /// Device-rate samples not yet converted; callers append to it.
    pub(crate) pending: Vec<f32>,
    resampled: Vec<Vec<f32>>,
}

#[cfg(feature = "cpal-output")]
impl MonoTo48k {
    pub(crate) fn new(sample_rate: u32, capacity: usize) -> Result<Self, AudioError> {
        let rate = sample_rate.max(1);
        let resampler = if rate == AUDIO_SAMPLE_RATE {
            None
        } else {
            Some(
                FastFixedIn::new(
                    f64::from(AUDIO_SAMPLE_RATE) / f64::from(rate),
                    1.0,
                    PolynomialDegree::Cubic,
                    (rate as usize / 100).max(1),
                    1,
                )
                .map_err(|error| AudioError::Device(error.to_string()))?,
            )
        };
        let resampled = resampler
            .as_ref()
            .map_or_else(Vec::new, |resampler| resampler.output_buffer_allocate(true));
        Ok(Self {
            resampler,
            pending: Vec::with_capacity(capacity),
            resampled,
        })
    }

    /// Convert every whole resampler chunk of `pending`, handing each run of
    /// 48 kHz samples to `emit`; a partial chunk waits for more input.
    pub(crate) fn convert(&mut self, mut emit: impl FnMut(&[f32])) -> Result<(), AudioError> {
        match &mut self.resampler {
            None => {
                emit(&self.pending);
                self.pending.clear();
            }
            Some(resampler) => {
                let chunk = resampler.input_frames_next();
                let mut offset = 0;
                while self.pending.len() - offset >= chunk {
                    let input = [&self.pending[offset..offset + chunk]];
                    let (_, produced) = resampler
                        .process_into_buffer(&input[..], self.resampled.as_mut_slice(), None)
                        .map_err(|error| AudioError::Device(error.to_string()))?;
                    emit(&self.resampled[0][..produced]);
                    offset += chunk;
                }
                self.pending.drain(..offset);
            }
        }
        Ok(())
    }
}

/// Non-real-time half: downmixes device frames to mono, resamples to 48 kHz
/// when the device runs at another rate, and emits exact 480-sample frames.
#[cfg(feature = "cpal-output")]
struct InputFramer {
    consumer: rtrb::Consumer<f32>,
    channels: usize,
    mono: MonoTo48k,
    frame: [f32; MIC_FRAME_SAMPLES],
    filled: usize,
}

#[cfg(feature = "cpal-output")]
impl InputFramer {
    /// Move everything the device has captured into the sink; returns the
    /// number of frames delivered.
    fn drain(&mut self, sink: &mut dyn AudioInputSink) -> Result<u64, AudioError> {
        let available = self.consumer.slots();
        let whole = available - available % self.channels;
        if whole > 0 {
            let chunk = self
                .consumer
                .read_chunk(whole)
                .expect("the only consumer can read every slot slots() reported");
            let (first, second) = chunk.as_slices();
            let scale = 1.0 / self.channels as f32;
            let (mut sum, mut channel) = (0.0f32, 0usize);
            for sample in first.iter().chain(second) {
                sum += sample;
                channel += 1;
                if channel == self.channels {
                    self.mono.pending.push(sum * scale);
                    sum = 0.0;
                    channel = 0;
                }
            }
            chunk.commit_all();
        }
        let Self {
            mono,
            frame,
            filled,
            ..
        } = self;
        let mut delivered = 0;
        mono.convert(|samples| delivered += emit_frames(frame, filled, samples, sink))?;
        Ok(delivered)
    }
}

#[cfg(feature = "cpal-output")]
fn emit_frames(
    frame: &mut [f32; MIC_FRAME_SAMPLES],
    filled: &mut usize,
    mut samples: &[f32],
    sink: &mut dyn AudioInputSink,
) -> u64 {
    let mut delivered = 0;
    while !samples.is_empty() {
        let take = (MIC_FRAME_SAMPLES - *filled).min(samples.len());
        frame[*filled..*filled + take].copy_from_slice(&samples[..take]);
        *filled += take;
        samples = &samples[take..];
        if *filled == MIC_FRAME_SAMPLES {
            sink.frame(frame);
            *filled = 0;
            delivered += 1;
        }
    }
    delivered
}

/// Build the ring shared by the device callback and the framer.
#[cfg(feature = "cpal-output")]
fn capture_ring(
    sample_rate: u32,
    channels: u16,
    state: Arc<InputState>,
    framer: Arc<OnceLock<Thread>>,
) -> Result<(CaptureWriter, InputFramer), AudioError> {
    let channels = usize::from(channels.max(1));
    let rate = sample_rate.max(1);
    let ring_frames = (rate as usize * CAPTURE_RING_MS / 1000).max(MIC_FRAME_SAMPLES);
    let (producer, consumer) = rtrb::RingBuffer::new(ring_frames * channels);
    let mono = MonoTo48k::new(rate, ring_frames)?;
    Ok((
        CaptureWriter {
            producer,
            channels,
            state,
            framer,
        },
        InputFramer {
            consumer,
            channels,
            mono,
            frame: [0.0; MIC_FRAME_SAMPLES],
            filled: 0,
        },
    ))
}

/// The framer worker. Dropping it stops and joins the thread.
#[cfg(feature = "cpal-output")]
struct FramerThread {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

#[cfg(feature = "cpal-output")]
impl FramerThread {
    fn spawn(
        mut framer: InputFramer,
        mut sink: impl AudioInputSink,
        state: Arc<InputState>,
    ) -> Result<Self, AudioError> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let handle = std::thread::Builder::new()
            .name("ferryx-mic-framer".into())
            .spawn(move || {
                while !stopped.load(Ordering::Acquire) {
                    match framer.drain(&mut sink) {
                        Ok(frames) => {
                            state.delivered_frames.fetch_add(frames, Ordering::Relaxed);
                        }
                        Err(error) => {
                            state.record(AudioInputEvent::Error(error.to_string()));
                            break;
                        }
                    }
                    // The device callback unparks this thread; the timeout only
                    // bounds a missed wake-up.
                    std::thread::park_timeout(FRAMER_WAKE_TIMEOUT);
                }
            })
            .map_err(|error| AudioError::Device(error.to_string()))?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    fn thread(&self) -> &Thread {
        self.handle
            .as_ref()
            .expect("framer thread exists until dropped")
            .thread()
    }
}

#[cfg(feature = "cpal-output")]
impl Drop for FramerThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            if handle.join().is_err() {
                tracing::error!("microphone framer thread panicked");
            }
        }
    }
}

/// An enumerated capture device handle (see [`AudioOutputDevice`]).
#[cfg(feature = "cpal-output")]
#[derive(Clone)]
pub struct AudioInputDevice {
    device: Device,
}

#[cfg(feature = "cpal-output")]
impl AudioInputDevice {
    pub fn name(&self) -> Result<String, AudioError> {
        crate::devices::name(&self.device)
    }

    /// True when the device offers any configuration the capture path can
    /// convert from.
    pub fn supports_capture(&self) -> Result<bool, AudioError> {
        Ok(self.input_plan()?.is_some())
    }

    fn input_plan(&self) -> Result<Option<StreamPlan>, AudioError> {
        Ok(select_input_plan(
            self.device.supported_input_configs().map_err(input_error)?,
        ))
    }
}

/// True when Windows refused the microphone: `E_ACCESSDENIED` from WASAPI. cpal reports a WASAPI
/// failure only as text, the system's localized message followed by the code; only the code is
/// matched. Elsewhere [`ensure_microphone_access`] is the one source of a refusal.
#[cfg(feature = "cpal-output")]
fn microphone_refused(error: &str) -> bool {
    cfg!(target_os = "windows") && error.contains("0x80070005")
}

/// The error of any step that opens or starts capture.
#[cfg(feature = "cpal-output")]
fn input_error(error: impl std::fmt::Display) -> AudioError {
    let message = error.to_string();
    if microphone_refused(&message) {
        AudioError::PermissionDenied
    } else {
        AudioError::Device(message)
    }
}

#[cfg(feature = "cpal-output")]
fn build_typed_input_stream<T>(
    device: &Device,
    config: &StreamConfig,
    mut writer: CaptureWriter,
    state: Arc<InputState>,
) -> Result<Stream, cpal::BuildStreamError>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let mut scratch = vec![0.0f32; usize::from(config.channels) * CALLBACK_SCRATCH_FRAMES];
    device.build_input_stream(
        config,
        move |input: &[T], info: &cpal::InputCallbackInfo| {
            let timestamp = info.timestamp();
            if let Some(latency) = timestamp.callback.duration_since(&timestamp.capture) {
                writer.note_capture_latency(latency);
            }
            for chunk in input.chunks(scratch.len()) {
                let converted = &mut scratch[..chunk.len()];
                for (destination, sample) in converted.iter_mut().zip(chunk) {
                    *destination = <f32 as FromSample<T>>::from_sample_(*sample);
                }
                writer.write(converted);
            }
        },
        move |error| state.record_stream_error(error),
        None,
    )
}

#[cfg(feature = "cpal-output")]
fn build_input_stream(
    device: &Device,
    config: &StreamConfig,
    format: SampleFormat,
    writer: CaptureWriter,
    state: Arc<InputState>,
) -> Result<Stream, AudioError> {
    let built = match format {
        SampleFormat::F32 => build_typed_input_stream::<f32>(device, config, writer, state),
        SampleFormat::I32 => build_typed_input_stream::<i32>(device, config, writer, state),
        SampleFormat::I16 => build_typed_input_stream::<i16>(device, config, writer, state),
        SampleFormat::F64 => build_typed_input_stream::<f64>(device, config, writer, state),
        SampleFormat::U16 => build_typed_input_stream::<u16>(device, config, writer, state),
        SampleFormat::U32 => build_typed_input_stream::<u32>(device, config, writer, state),
        SampleFormat::I8 => build_typed_input_stream::<i8>(device, config, writer, state),
        SampleFormat::U8 => build_typed_input_stream::<u8>(device, config, writer, state),
        _ => return Err(AudioError::UnsupportedInputConfig),
    };
    built.map_err(input_error)
}

/// Active CPAL microphone capture. Device audio of any rate, layout and common
/// sample format becomes 48 kHz mono f32 in exact [`MIC_FRAME_SAMPLES`] frames
/// delivered to an [`AudioInputSink`] on a worker thread; the device callback
/// only copies into a lock-free ring. Drop stops the stream, then the worker.
#[cfg(feature = "cpal-output")]
pub struct CpalAudioInput {
    stream: Option<Stream>,
    state: Arc<InputState>,
    // Declared after `stream` so the worker is joined only once the device has stopped.
    _framer: FramerThread,
}

#[cfg(feature = "cpal-output")]
impl CpalAudioInput {
    pub fn input_devices() -> Result<Vec<AudioInputDevice>, AudioError> {
        Ok(crate::devices::list(Direction::Input)?
            .into_iter()
            .map(|device| AudioInputDevice { device })
            .collect())
    }

    pub fn default_input_device() -> Result<AudioInputDevice, AudioError> {
        cpal::default_host()
            .default_input_device()
            .map(|device| AudioInputDevice { device })
            .ok_or(AudioError::NoInputDevice)
    }

    /// `None` selects the current default. An explicit device never silently
    /// falls back. On macOS this may block until the user answers the
    /// microphone permission prompt, so call it off the UI thread.
    pub fn start_on_device(
        device: Option<&AudioInputDevice>,
        sink: impl AudioInputSink,
    ) -> Result<Self, AudioError> {
        Self::start_inner(device, sink, None)
    }

    /// Like [`Self::start_on_device`], also reporting disconnects and stream
    /// errors on `events`.
    pub fn start_with_events(
        device: Option<&AudioInputDevice>,
        sink: impl AudioInputSink,
        events: SyncSender<AudioInputEvent>,
    ) -> Result<Self, AudioError> {
        Self::start_inner(device, sink, Some(events))
    }

    fn start_inner(
        selected: Option<&AudioInputDevice>,
        sink: impl AudioInputSink,
        events: Option<SyncSender<AudioInputEvent>>,
    ) -> Result<Self, AudioError> {
        ensure_microphone_access()?;
        let device = match selected {
            Some(device) => device.clone(),
            None => Self::default_input_device()?,
        };
        let plan = device
            .input_plan()?
            .ok_or(AudioError::UnsupportedInputConfig)?;
        let state = Arc::new(InputState {
            events,
            ..InputState::default()
        });
        let framer_thread = Arc::new(OnceLock::new());
        // Each attempt gets a fresh ring: a rejected stream takes its writer with it.
        let attempt = |buffer_size| -> Result<(Stream, InputFramer), AudioError> {
            let (writer, framer) = capture_ring(
                plan.sample_rate,
                plan.channels,
                state.clone(),
                framer_thread.clone(),
            )?;
            let config = StreamConfig {
                channels: plan.channels,
                sample_rate: plan.sample_rate,
                buffer_size,
            };
            let stream =
                build_input_stream(&device.device, &config, plan.format, writer, state.clone())?;
            Ok((stream, framer))
        };
        let mut buffer_frames = plan.buffer_frames.unwrap_or(0);
        let (stream, framer) = match plan.buffer_frames {
            Some(frames) => attempt(BufferSize::Fixed(frames)).or_else(|_| {
                buffer_frames = 0;
                attempt(BufferSize::Default)
            })?,
            None => attempt(BufferSize::Default)?,
        };
        state
            .input_sample_rate
            .store(plan.sample_rate, Ordering::Relaxed);
        state
            .input_channels
            .store(u32::from(plan.channels), Ordering::Relaxed);
        state.buffer_frames.store(buffer_frames, Ordering::Relaxed);
        let worker = FramerThread::spawn(framer, sink, state.clone())?;
        let _ = framer_thread.set(worker.thread().clone());
        // Own the stream before play: a start failure follows the same cleanup path.
        let input = Self {
            stream: Some(stream),
            state,
            _framer: worker,
        };
        input.stream().play().map_err(input_error)?;
        Ok(input)
    }

    pub fn stream(&self) -> &Stream {
        self.stream
            .as_ref()
            .expect("stream exists until input is dropped")
    }

    /// Snapshot of cumulative counters; never blocks the device callback.
    pub fn status(&self) -> Result<AudioInputStatus, AudioError> {
        Ok(self.state.snapshot())
    }
}

#[cfg(feature = "cpal-output")]
impl Drop for CpalAudioInput {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            if let Err(error) = stream.pause() {
                self.state.record(AudioInputEvent::Error(error.to_string()));
            }
            drop(stream);
        }
    }
}

#[cfg(all(feature = "cpal-output", any(target_os = "macos", test)))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MicrophoneAccess {
    Granted,
    Denied,
    Undetermined,
}

/// Map an `AVAuthorizationStatus` (NotDetermined 0, Restricted 1, Denied 2,
/// Authorized 3). Unknown values fail closed.
#[cfg(all(feature = "cpal-output", any(target_os = "macos", test)))]
fn microphone_access(status: isize) -> MicrophoneAccess {
    match status {
        0 => MicrophoneAccess::Undetermined,
        3 => MicrophoneAccess::Granted,
        _ => MicrophoneAccess::Denied,
    }
}

/// macOS TCC preflight: CoreAudio delivers silence instead of an error when
/// the app lacks microphone access, so ask AVFoundation before opening.
#[cfg(all(feature = "cpal-output", target_os = "macos"))]
fn ensure_microphone_access() -> Result<(), AudioError> {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_av_foundation::{AVCaptureDevice, AVMediaTypeAudio};

    // SAFETY: AVMediaTypeAudio is an immutable AVFoundation constant.
    let media_type = unsafe { AVMediaTypeAudio }
        .ok_or_else(|| AudioError::Device("AVMediaTypeAudio is unavailable".into()))?;
    // SAFETY: audio is one of the two media types this class method accepts.
    let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(media_type) };
    match microphone_access(status.0) {
        MicrophoneAccess::Granted => Ok(()),
        MicrophoneAccess::Denied => Err(AudioError::PermissionDenied),
        MicrophoneAccess::Undetermined => {
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            let handler = RcBlock::new(move |granted: Bool| {
                let _ = sender.try_send(granted.as_bool());
            });
            // SAFETY: audio media type as above; the block owns its sender and
            // may run on any dispatch queue.
            unsafe {
                AVCaptureDevice::requestAccessForMediaType_completionHandler(media_type, &handler)
            };
            match receiver.recv_timeout(MICROPHONE_PROMPT_TIMEOUT) {
                Ok(true) => Ok(()),
                Ok(false) => Err(AudioError::PermissionDenied),
                Err(_) => Err(AudioError::Device(
                    "the microphone permission request was not answered".into(),
                )),
            }
        }
    }
}

#[cfg(all(feature = "cpal-output", not(target_os = "macos")))]
fn ensure_microphone_access() -> Result<(), AudioError> {
    Ok(())
}

#[cfg(target_os = "ios")]
pub fn activate_ios_audio_session() -> Result<(), AudioError> {
    use std::ffi::{c_char, c_void};

    #[link(name = "objc", kind = "dylib")]
    #[link(name = "AVFoundation", kind = "framework")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }

    unsafe {
        let cls = objc_getClass(b"AVAudioSession\0".as_ptr() as *const c_char);
        if cls.is_null() {
            return Err(AudioError::Device("AVAudioSession class not found".into()));
        }
        let sel_shared = sel_registerName(b"sharedInstance\0".as_ptr() as *const c_char);
        let msg_send_cls: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let session = msg_send_cls(cls, sel_shared);
        if session.is_null() {
            return Err(AudioError::Device(
                "AVAudioSession sharedInstance is null".into(),
            ));
        }

        let nsstring_cls = objc_getClass(b"NSString\0".as_ptr() as *const c_char);
        let sel_string_with_utf8 =
            sel_registerName(b"stringWithUTF8String:\0".as_ptr() as *const c_char);
        let msg_send_str: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            *const c_char,
        ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());
        let category = msg_send_str(
            nsstring_cls,
            sel_string_with_utf8,
            b"AVAudioSessionCategoryPlayback\0".as_ptr() as *const c_char,
        );

        let sel_set_category = sel_registerName(b"setCategory:error:\0".as_ptr() as *const c_char);
        let mut err: *mut c_void = std::ptr::null_mut();
        let msg_send_set_cat: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            *mut c_void,
            *mut *mut c_void,
        ) -> bool = std::mem::transmute(objc_msgSend as *const ());
        let cat_ok = msg_send_set_cat(session, sel_set_category, category, &mut err);
        if !cat_ok {
            return Err(AudioError::Device(
                "Failed to set AVAudioSessionCategoryPlayback".into(),
            ));
        }

        let sel_set_active = sel_registerName(b"setActive:error:\0".as_ptr() as *const c_char);
        let msg_send_set_active: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            bool,
            *mut *mut c_void,
        ) -> bool = std::mem::transmute(objc_msgSend as *const ());
        let active_ok = msg_send_set_active(session, sel_set_active, true, &mut err);
        if !active_ok {
            return Err(AudioError::Device(
                "Failed to activate AVAudioSession".into(),
            ));
        }
    }
    Ok(())
}

#[cfg(not(target_os = "ios"))]
pub fn activate_ios_audio_session() -> Result<(), AudioError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{sync_channel, TryRecvError};

    fn renderer(queue: &AudioQueue) -> AudioRenderer {
        AudioRenderer::new(queue.clone(), AUDIO_SAMPLE_RATE, AUDIO_CHANNELS)
    }

    #[test]
    fn callback_events_report_consumption_and_preserve_errors_when_full() {
        let (sender, receiver) = sync_channel(1);
        let callbacks = CallbackState::new(Some(sender));
        let queue = AudioQueue::default();
        let mut renderer = renderer(&queue);
        queue.push_samples([0.125, -0.25]).unwrap();
        let mut output = [123.0; 4];
        callbacks.render(&mut renderer, &mut output);
        assert_eq!(output, [0.125, -0.25, 0.0, 0.0]);
        callbacks.render(&mut renderer, &mut output); // Full channel must not block.
        callbacks.record_error("test-device-disconnected".into());
        assert_eq!(
            receiver.try_recv().unwrap(),
            AudioOutputEvent::Callback {
                consumed_samples: 2,
                total_consumed_samples: 2,
            }
        );
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
        let status = callbacks.snapshot(&queue);
        assert_eq!(status.callback_count, 2);
        assert_eq!(status.consumed_samples, 2);
        assert_eq!(status.error_count, 1);
        assert_eq!(
            status.last_error.as_deref(),
            Some("test-device-disconnected")
        );
        drop(receiver);
        callbacks.render(&mut renderer, &mut output); // Disconnected channel also cannot block.
        assert_eq!(callbacks.snapshot(&queue).callback_count, 3);
    }

    #[cfg(feature = "cpal-output")]
    #[test]
    fn only_a_lost_device_marks_the_output_disconnected() {
        let queue = AudioQueue::default();
        let callbacks = CallbackState::new(None);
        callbacks.record_stream_error(cpal::StreamError::BufferUnderrun);
        assert!(!callbacks.snapshot(&queue).disconnected);
        for error in [
            cpal::StreamError::DeviceNotAvailable,
            cpal::StreamError::StreamInvalidated,
        ] {
            let callbacks = CallbackState::new(None);
            callbacks.record_stream_error(error);
            let status = callbacks.snapshot(&queue);
            assert!(status.disconnected);
            assert_eq!(status.error_count, 1);
        }
    }

    #[test]
    fn callback_records_timing_without_locking_status() {
        let callbacks = CallbackState::new(None);
        let queue = AudioQueue::default();
        let mut renderer = renderer(&queue);
        let mut output = [0.0; 4];
        for _ in 0..3 {
            callbacks.render(&mut renderer, &mut output);
        }
        let status = callbacks.snapshot(&queue);
        assert_eq!(status.callback_count, 3);
        assert!(status.callback_interval_max_us >= status.callback_interval_avg_us);
    }

    #[test]
    fn trailing_partial_output_frame_is_silenced() {
        let queue = AudioQueue::default();
        queue.push_samples([0.5, -0.5]).unwrap();
        let mut output = [123.0; 3];
        let stats = renderer(&queue).render(&mut output);
        assert_eq!(output, [0.5, -0.5, 0.0]);
        assert_eq!(stats.consumed_samples, 2);
    }

    #[test]
    fn underrun_slots_are_counted_in_queue_state_and_status() {
        let queue = AudioQueue::default();
        queue.push_samples([0.125, -0.25]).unwrap();
        let mut output = [0.0; 6];
        assert_eq!(queue.drain_into(&mut output).unwrap(), 2);
        assert_eq!(queue.underrun_samples().unwrap(), 4);

        let callbacks = CallbackState::new(None);
        callbacks.render(&mut renderer(&queue), &mut output); // All six slots underrun again.
        let status = callbacks.snapshot(&queue);
        assert_eq!(status.consumed_samples, 0);
        assert_eq!(status.underrun_samples, 10);
    }

    #[test]
    fn mono_output_downmixes_and_wide_output_pads_silence() {
        let queue = AudioQueue::default();
        queue.push_samples([0.5, -0.25, 1.0, 0.0]).unwrap();
        let mut mono = [0.0; 2];
        AudioRenderer::new(queue.clone(), AUDIO_SAMPLE_RATE, 1).render(&mut mono);
        assert_eq!(mono, [0.125, 0.5]);
        queue.push_samples([0.5, -0.25]).unwrap();
        let mut wide = [9.0; 6];
        AudioRenderer::new(queue, AUDIO_SAMPLE_RATE, 6).render(&mut wide);
        assert_eq!(wide, [0.5, -0.25, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn volume_and_mute_apply_before_conversion() {
        let queue = AudioQueue::default();
        queue.set_volume(0.5).unwrap();
        queue.push_samples([1.0, 0.5]).unwrap();
        let mut mono = [0.0; 1];
        AudioRenderer::new(queue.clone(), AUDIO_SAMPLE_RATE, 1).render(&mut mono);
        assert_eq!(mono, [0.375]);
        queue.set_muted(true).unwrap();
        queue.push_samples([1.0, 0.5]).unwrap();
        AudioRenderer::new(queue.clone(), AUDIO_SAMPLE_RATE, 1).render(&mut mono);
        assert_eq!(mono, [0.0]);
        assert_eq!(queue.queued_samples().unwrap(), 0);
    }

    #[test]
    fn rate_conversion_consumes_input_in_proportion() {
        // 48 kHz wire -> 24 kHz device consumes two wire frames per output frame.
        let queue = AudioQueue::default();
        let ramp: Vec<f32> = (0..400).flat_map(|i| [i as f32 / 1000.0; 2]).collect();
        queue.push_samples(ramp).unwrap();
        let mut output = vec![0.0; 100 * 2];
        let mut renderer =
            AudioRenderer::new(queue.clone(), 24_000, 2).with_target_occupancy_frames(0);
        let stats = renderer.render(&mut output);
        assert_eq!(output[2], 0.002);
        assert_eq!(stats.underrun_samples, 0);
        assert!(queue.queued_samples().unwrap() <= (400 - 200) * 2);
        // 44.1 kHz device: interpolated output stays between neighbouring inputs.
        let queue = AudioQueue::default();
        queue
            .push_samples((0..200).flat_map(|i| [i as f32 / 200.0; 2]))
            .unwrap();
        let mut output = vec![0.0; 100 * 2];
        let stats = AudioRenderer::new(queue, 44_100, 2)
            .with_target_occupancy_frames(0)
            .render(&mut output);
        assert_eq!(stats.underrun_samples, 0);
        assert!(output.chunks(2).all(|f| f[0] == f[1]));
        assert!(output
            .chunks(2)
            .collect::<Vec<_>>()
            .windows(2)
            .all(|w| w[1][0] > w[0][0]));
    }

    #[test]
    fn drift_controller_sheds_backlog_and_stays_bounded() {
        // Producer runs 0.5% faster than the (nominal 48 kHz) device clock.
        let queue = AudioQueue::default();
        let mut renderer = renderer(&queue);
        let mut output = vec![0.0; 480 * 2];
        let packet: Vec<f32> = vec![0.1; 482 * 2];
        let mut max_drift = 0;
        for _ in 0..3000 {
            queue.push_samples(packet.iter().copied()).unwrap();
            let stats = renderer.render(&mut output);
            max_drift = max_drift.max(stats.drift_ppm);
        }
        assert!(max_drift > 0, "controller never engaged");
        assert_eq!(
            queue.dropped_samples(),
            0,
            "backlog clipped instead of trimmed"
        );
        assert_eq!(queue.underrun_samples().unwrap(), 0);
        assert!(queue.queued_samples().unwrap() < AUDIO_QUEUE_CAPACITY);
    }

    #[test]
    fn ring_overflow_counts_dropped_and_clear_is_immediate() {
        let queue = AudioQueue::default();
        queue
            .push_samples((0..AUDIO_QUEUE_CAPACITY / 2 + 10).flat_map(|i| [i as f32; 2]))
            .unwrap();
        assert_eq!(queue.dropped_samples(), 20);
        queue.clear().unwrap();
        assert_eq!(queue.queued_samples().unwrap(), 0);
        let mut out = [1.0; 2];
        assert_eq!(queue.drain_into(&mut out).unwrap(), 0);
    }

    #[test]
    fn concurrent_producer_and_consumer_never_observe_torn_frames() {
        // Every frame is [n, -n]; recycled/torn slots would break the pairing
        // or the monotonic order.
        let queue = AudioQueue::default();
        let producer = queue.clone();
        let handle = std::thread::spawn(move || {
            for chunk in 0..2000u32 {
                producer
                    .push_samples((0..64).flat_map(|i| {
                        let n = (chunk * 64 + i) as f32;
                        [n, -n]
                    }))
                    .unwrap();
            }
        });
        let mut last = -1.0f32;
        let mut out = [0.0f32; 128];
        while !handle.is_finished() || queue.queued_samples().unwrap() > 0 {
            // One frame per drain so a mid-stream underrun cannot interleave
            // silence with real frames in the checked slice.
            let consumed = queue.drain_into(&mut out[..2]).unwrap();
            for frame in out[..consumed].chunks(2) {
                assert_eq!(frame[0], -frame[1]);
                assert!(frame[0] > last, "{} !> {}", frame[0], last);
                last = frame[0];
            }
        }
        handle.join().unwrap();
    }

    #[cfg(feature = "cpal-output")]
    fn range(
        channels: u16,
        min: u32,
        max: u32,
        format: SampleFormat,
        buffer: SupportedBufferSize,
    ) -> SupportedStreamConfigRange {
        SupportedStreamConfigRange::new(channels, min, max, buffer, format)
    }

    #[cfg(feature = "cpal-output")]
    #[test]
    fn output_plan_prefers_exact_rate_then_stereo_then_f32() {
        let unknown = SupportedBufferSize::Unknown;
        let plan = select_output_plan([
            range(2, 44_100, 44_100, SampleFormat::F32, unknown),
            range(6, 44_100, 96_000, SampleFormat::I16, unknown),
            range(2, 44_100, 96_000, SampleFormat::I16, unknown),
            range(2, 44_100, 96_000, SampleFormat::F32, unknown),
        ])
        .unwrap();
        assert_eq!(
            (plan.channels, plan.sample_rate, plan.format),
            (2, 48_000, SampleFormat::F32)
        );
        // Mono-only / 44.1 kHz-only / 16-bit-only devices are still usable.
        let plan =
            select_output_plan([range(1, 44_100, 44_100, SampleFormat::I16, unknown)]).unwrap();
        assert_eq!(
            (plan.channels, plan.sample_rate, plan.format),
            (1, 44_100, SampleFormat::I16)
        );
        // Rate above the device range clamps to the nearest supported rate.
        let plan =
            select_output_plan([range(2, 8_000, 32_000, SampleFormat::F32, unknown)]).unwrap();
        assert_eq!(plan.sample_rate, 32_000);
        assert!(
            select_output_plan([range(2, 48_000, 48_000, SampleFormat::I64, unknown)]).is_none()
        );
        assert!(select_output_plan([]).is_none());
    }

    #[cfg(feature = "cpal-output")]
    #[test]
    fn output_plan_requests_clamped_low_latency_buffer() {
        let buffer = |min, max| SupportedBufferSize::Range { min, max };
        let plan = select_output_plan([range(
            2,
            48_000,
            48_000,
            SampleFormat::F32,
            buffer(64, 4096),
        )])
        .unwrap();
        assert_eq!(plan.buffer_frames, Some(480));
        let plan = select_output_plan([range(
            2,
            48_000,
            48_000,
            SampleFormat::F32,
            buffer(1024, 4096),
        )])
        .unwrap();
        assert_eq!(plan.buffer_frames, Some(1024));
        let plan = select_output_plan([range(
            2,
            48_000,
            48_000,
            SampleFormat::F32,
            SupportedBufferSize::Unknown,
        )])
        .unwrap();
        assert_eq!(plan.buffer_frames, None);
    }

    #[test]
    fn synthetic_five_second_stream_drains_without_underrun() {
        let queue = AudioQueue::default();
        let sample_count = AUDIO_SAMPLE_RATE as usize * AUDIO_CHANNELS as usize * 5;
        let chunk_samples = 480 * AUDIO_CHANNELS as usize;
        let mut total_consumed = 0;
        for start in (0..sample_count).step_by(chunk_samples) {
            let expected: Vec<_> = (start..start + chunk_samples)
                .map(|sample| (sample as f32 * 0.01).sin())
                .collect();
            queue.push_samples(expected.iter().copied()).unwrap();
            let mut output = vec![0.0; chunk_samples];
            total_consumed += queue.drain_into(&mut output).unwrap();
            assert_eq!(output, expected);
            assert_eq!(queue.queued_samples().unwrap(), 0);
        }
        assert_eq!(total_consumed, sample_count);
    }

    #[cfg(feature = "cpal-output")]
    fn capture_pipeline(
        sample_rate: u32,
        channels: u16,
    ) -> (CaptureWriter, InputFramer, Arc<InputState>) {
        let state = Arc::new(InputState::default());
        let (writer, framer) = capture_ring(
            sample_rate,
            channels,
            state.clone(),
            Arc::new(OnceLock::new()),
        )
        .unwrap();
        (writer, framer, state)
    }

    #[cfg(feature = "cpal-output")]
    fn frame_collector() -> (
        impl AudioInputSink,
        std::sync::mpsc::Receiver<[f32; MIC_FRAME_SAMPLES]>,
    ) {
        let (sender, receiver) = std::sync::mpsc::channel();
        let sink = move |pcm: &[f32; MIC_FRAME_SAMPLES]| {
            let _ = sender.send(*pcm);
        };
        (sink, receiver)
    }

    /// Deterministic pseudo-random callback sizes (xorshift32) in `0..=max`.
    #[cfg(feature = "cpal-output")]
    struct CallbackSizes(u32);

    #[cfg(feature = "cpal-output")]
    impl CallbackSizes {
        fn next(&mut self, max: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0 as usize % (max + 1)
        }
    }

    #[cfg(feature = "cpal-output")]
    #[test]
    fn mic_framer_emits_exact_frames_from_arbitrary_callback_sizes() {
        let (mut writer, mut framer, state) = capture_pipeline(AUDIO_SAMPLE_RATE, 1);
        let (mut sink, frames) = frame_collector();
        let mut sizes = CallbackSizes(0x9E37_79B9);
        let mut sent: Vec<f32> = Vec::new();
        let mut callbacks = 0u64;
        while sent.len() < AUDIO_SAMPLE_RATE as usize {
            let start = sent.len();
            let chunk: Vec<f32> = (start..start + sizes.next(1500))
                .map(|index| index as f32 / 65_536.0)
                .collect();
            writer.write(&chunk);
            callbacks += 1;
            sent.extend_from_slice(&chunk);
            framer.drain(&mut sink).unwrap();
        }
        writer.write(&[]);
        callbacks += 1;
        framer.drain(&mut sink).unwrap();
        let received: Vec<f32> = frames.try_iter().flatten().collect();
        assert_eq!(
            received.len(),
            sent.len() / MIC_FRAME_SAMPLES * MIC_FRAME_SAMPLES
        );
        assert_eq!(received[..], sent[..received.len()]);
        let status = state.snapshot();
        assert_eq!(status.callback_count, callbacks);
        assert_eq!(status.captured_frames, sent.len() as u64);
        assert_eq!((status.dropped_frames, status.malformed_samples), (0, 0));
    }

    #[cfg(feature = "cpal-output")]
    #[test]
    fn mic_framer_drops_partial_callbacks_without_shifting_channels() {
        let (mut writer, mut framer, state) = capture_pipeline(AUDIO_SAMPLE_RATE, 2);
        let (mut sink, frames) = frame_collector();
        writer.write(&[]);
        writer.write(&[0.25]);
        writer.write(&[0.5, 0.0, 9.0]);
        writer.write(&[0.25f32, -0.75].repeat(MIC_FRAME_SAMPLES - 1));
        framer.drain(&mut sink).unwrap();
        let frame = frames.try_recv().unwrap();
        assert_eq!(frame[0], 0.25);
        assert!(frame[1..].iter().all(|&sample| sample == -0.25));
        assert!(frames.try_recv().is_err());
        let status = state.snapshot();
        assert_eq!(status.callback_count, 4);
        assert_eq!(status.malformed_samples, 2);
        assert_eq!(status.captured_frames, MIC_FRAME_SAMPLES as u64);
    }

    #[cfg(feature = "cpal-output")]
    #[test]
    fn mic_ring_overflow_drops_whole_frames_and_keeps_alignment() {
        let (mut writer, mut framer, state) = capture_pipeline(AUDIO_SAMPLE_RATE, 2);
        let (mut sink, frames) = frame_collector();
        let ring_frames = AUDIO_SAMPLE_RATE as usize * CAPTURE_RING_MS / 1000;
        writer.write(&[0.5f32, 0.5].repeat(ring_frames - 1));
        writer.write(&[1.0f32, -0.5].repeat(3));
        let status = state.snapshot();
        assert_eq!(status.captured_frames, ring_frames as u64);
        assert_eq!(status.dropped_frames, 2);
        framer.drain(&mut sink).unwrap();
        let received: Vec<f32> = frames.try_iter().flatten().collect();
        assert_eq!(received.len(), ring_frames);
        assert!(received[..ring_frames - 1]
            .iter()
            .all(|&sample| sample == 0.5));
        assert_eq!(received[ring_frames - 1], 0.25);
    }

    #[cfg(feature = "cpal-output")]
    #[test]
    fn mic_resampler_turns_44k1_stereo_into_48k_mono_and_keeps_the_tone() {
        use std::f64::consts::{PI, SQRT_2};
        const RATE: u32 = 44_100;
        const TONE: f64 = 1_000.0;
        const AMPLITUDE: f64 = 0.5;
        let (mut writer, mut framer, state) = capture_pipeline(RATE, 2);
        let (mut sink, frames) = frame_collector();
        let mut sizes = CallbackSizes(0x1234_5678);
        let total = RATE as usize * 2;
        let mut written = 0;
        while written < total {
            let count = sizes.next(1024).min(total - written);
            let chunk: Vec<f32> = (written..written + count)
                .flat_map(|n| {
                    let phase = 2.0 * PI * TONE * n as f64 / f64::from(RATE);
                    let sample = (AMPLITUDE * phase.sin()) as f32;
                    [sample, sample]
                })
                .collect();
            writer.write(&chunk);
            written += count;
            framer.drain(&mut sink).unwrap();
        }
        let output: Vec<f32> = frames.try_iter().flatten().collect();
        let expected = total as f64 * f64::from(AUDIO_SAMPLE_RATE) / f64::from(RATE);
        assert!(
            (output.len() as f64 - expected).abs() <= (3 * MIC_FRAME_SAMPLES) as f64,
            "{} samples for {expected}",
            output.len()
        );
        // Skip the resampler warm-up, then measure frequency from interpolated
        // rising zero crossings and amplitude from RMS.
        let tail = &output[MIC_FRAME_SAMPLES..];
        let crossings: Vec<f64> = tail
            .windows(2)
            .enumerate()
            .filter(|(_, pair)| pair[0] < 0.0 && pair[1] >= 0.0)
            .map(|(index, pair)| {
                let (a, b) = (f64::from(pair[0]), f64::from(pair[1]));
                index as f64 + a / (a - b)
            })
            .collect();
        let span = crossings.last().unwrap() - crossings[0];
        let frequency = (crossings.len() - 1) as f64 * f64::from(AUDIO_SAMPLE_RATE) / span;
        assert!(
            (frequency - TONE).abs() / TONE < 0.01,
            "frequency {frequency}"
        );
        let mean_square =
            tail.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / tail.len() as f64;
        let amplitude = mean_square.sqrt() * SQRT_2;
        assert!(
            (amplitude - AMPLITUDE).abs() / AMPLITUDE < 0.01,
            "amplitude {amplitude}"
        );
        assert_eq!(state.snapshot().dropped_frames, 0);
    }

    #[cfg(feature = "cpal-output")]
    #[test]
    fn mic_stream_errors_surface_disconnects_and_never_block() {
        let (sender, events) = sync_channel(2);
        let state = InputState {
            events: Some(sender),
            ..InputState::default()
        };
        state.record_stream_error(cpal::StreamError::BackendSpecific {
            err: cpal::BackendSpecificError {
                description: "glitch".into(),
            },
        });
        assert!(!state.snapshot().disconnected);
        state.record_stream_error(cpal::StreamError::DeviceNotAvailable);
        // The channel is full now; recording must still return.
        state.record_stream_error(cpal::StreamError::StreamInvalidated);
        assert!(matches!(
            events.try_recv().unwrap(),
            AudioInputEvent::Error(message) if message.contains("glitch")
        ));
        assert_eq!(
            events.try_recv().unwrap(),
            AudioInputEvent::Disconnected(cpal::StreamError::DeviceNotAvailable.to_string())
        );
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        let status = state.snapshot();
        assert!(status.disconnected);
        assert_eq!(status.error_count, 3);
        assert_eq!(
            status.last_error,
            Some(cpal::StreamError::StreamInvalidated.to_string())
        );
    }

    #[cfg(feature = "cpal-output")]
    #[test]
    fn mic_access_denied_is_a_refused_permission_on_windows_only() {
        let backend = |description: &str| cpal::BackendSpecificError {
            description: description.into(),
        };
        let windows = cfg!(target_os = "windows");
        for denied in [
            "Access is denied. (0x80070005)",
            "Zugriff verweigert (0x80070005)",
        ] {
            for error in [
                input_error(cpal::SupportedStreamConfigsError::from(backend(denied))),
                input_error(cpal::BuildStreamError::from(backend(denied))),
                input_error(cpal::PlayStreamError::from(backend(denied))),
            ] {
                assert_eq!(
                    matches!(error, AudioError::PermissionDenied),
                    windows,
                    "{error}"
                );
            }
        }
        let other = "The device is in use. (0x8889000A)";
        assert!(matches!(
            input_error(cpal::BuildStreamError::from(backend(other))),
            AudioError::Device(message) if message.contains(other)
        ));

        // WASAPI starts the stream on its own thread, so a refusal there arrives as an event.
        let (sender, events) = sync_channel(1);
        let state = InputState {
            events: Some(sender),
            ..InputState::default()
        };
        state.record_stream_error(backend("Access is denied. (0x80070005)").into());
        assert_eq!(
            matches!(
                events.try_recv().unwrap(),
                AudioInputEvent::PermissionDenied(_)
            ),
            windows
        );
    }

    #[cfg(feature = "cpal-output")]
    #[test]
    fn mic_framer_thread_delivers_frames_when_the_callback_wakes_it() {
        let state = Arc::new(InputState::default());
        let wake = Arc::new(OnceLock::new());
        let (mut writer, framer) =
            capture_ring(AUDIO_SAMPLE_RATE, 1, state.clone(), wake.clone()).unwrap();
        let (sink, frames) = frame_collector();
        let worker = FramerThread::spawn(framer, sink, state.clone()).unwrap();
        wake.set(worker.thread().clone()).unwrap();
        writer.write(&[0.5; 2 * MIC_FRAME_SAMPLES]);
        for _ in 0..2 {
            let frame = frames.recv_timeout(Duration::from_secs(10)).unwrap();
            assert!(frame.iter().all(|&sample| sample == 0.5));
        }
        drop(worker);
        assert_eq!(state.snapshot().delivered_frames, 2);
        // The joined worker dropped the sink.
        assert_eq!(frames.try_recv(), Err(TryRecvError::Disconnected));
    }

    #[cfg(feature = "cpal-output")]
    #[test]
    fn microphone_permission_maps_av_authorization_status_and_fails_closed() {
        assert_eq!(microphone_access(3), MicrophoneAccess::Granted);
        assert_eq!(microphone_access(0), MicrophoneAccess::Undetermined);
        for status in [1, 2, 4, -1] {
            assert_eq!(microphone_access(status), MicrophoneAccess::Denied);
        }
        #[cfg(target_os = "macos")]
        {
            use objc2_av_foundation::AVAuthorizationStatus as Status;
            assert_eq!(
                microphone_access(Status::Authorized.0),
                MicrophoneAccess::Granted
            );
            assert_eq!(
                microphone_access(Status::NotDetermined.0),
                MicrophoneAccess::Undetermined
            );
            assert_eq!(
                microphone_access(Status::Denied.0),
                MicrophoneAccess::Denied
            );
            assert_eq!(
                microphone_access(Status::Restricted.0),
                MicrophoneAccess::Denied
            );
        }
    }

    #[cfg(feature = "cpal-output")]
    #[test]
    fn input_plan_prefers_exact_rate_then_mono_then_f32() {
        let unknown = SupportedBufferSize::Unknown;
        let plan = select_input_plan([
            range(2, 48_000, 48_000, SampleFormat::F32, unknown),
            range(1, 48_000, 48_000, SampleFormat::I16, unknown),
            range(1, 44_100, 44_100, SampleFormat::F32, unknown),
        ])
        .unwrap();
        assert_eq!(
            (plan.channels, plan.sample_rate, plan.format),
            (1, 48_000, SampleFormat::I16)
        );
        // A 44.1 kHz stereo-only device is still usable (resampled + downmixed).
        let plan =
            select_input_plan([range(2, 44_100, 44_100, SampleFormat::F32, unknown)]).unwrap();
        assert_eq!((plan.channels, plan.sample_rate), (2, 44_100));
        assert!(select_input_plan([]).is_none());
    }

    #[cfg(feature = "voice-processing")]
    #[test]
    fn far_end_tap_follows_whichever_renderer_holds_it() {
        let queue = AudioQueue::default();
        queue.set_volume(0.5).unwrap();
        let mut tap = queue.attach_far_end_tap();
        let mut played = Vec::new();
        let mut first = AudioRenderer::new(queue.clone(), 48_000, 2);
        queue.push_samples([0.4, 0.4].repeat(480)).unwrap();
        first.render(&mut [0.0; 960]);
        assert_eq!(
            tap.read(&mut played),
            TapRead::StreamChanged {
                sample_rate: 48_000
            }
        );
        queue.push_samples([0.4, 0.4].repeat(480)).unwrap();
        first.render(&mut [0.0; 960]);
        assert_eq!(tap.read(&mut played), TapRead::Samples);
        assert_eq!(
            played.len(),
            960,
            "what the first stream played before the first read is kept"
        );
        assert!(
            played.iter().all(|sample| (sample - 0.2).abs() < 1e-6),
            "the tap carries post-volume mono"
        );

        // RdAudioPlayer::set_output_device starts the new stream first.
        let mut second = AudioRenderer::new(queue.clone(), 44_100, 2);
        second.render(&mut [0.0; 882]);
        played.clear();
        assert_eq!(tap.read(&mut played), TapRead::Samples);
        assert!(played.is_empty(), "only the holder feeds the tap");
        drop(first);
        second.render(&mut [0.0; 882]);
        assert_eq!(
            tap.read(&mut played),
            TapRead::StreamChanged {
                sample_rate: 44_100
            }
        );
        second.render(&mut [0.0; 882]);
        assert_eq!(tap.read(&mut played), TapRead::Samples);
        assert_eq!(played.len(), 441, "played silence is tapped too");
    }

    #[cfg(feature = "voice-processing")]
    #[test]
    fn far_end_tap_starts_over_with_the_stream_that_replaces_a_dead_one() {
        let queue = AudioQueue::default();
        let mut tap = queue.attach_far_end_tap();
        let mut played = Vec::new();
        let mut dead = AudioRenderer::new(queue.clone(), 48_000, 2);
        dead.note_playback_latency(Duration::from_millis(20));
        dead.render(&mut [0.0; 960]);
        assert_eq!(
            tap.read(&mut played),
            TapRead::StreamChanged {
                sample_rate: 48_000
            }
        );
        assert_eq!(tap.playback_latency(), Some(Duration::from_millis(20)));

        // The audio service dies: this last sound was rendered but not read yet.
        queue.push_samples([0.4, 0.4].repeat(480)).unwrap();
        dead.render(&mut [0.0; 960]);
        drop(dead);

        for (latency, expected) in [
            (
                Some(Duration::from_millis(35)),
                Some(Duration::from_millis(35)),
            ),
            // A device that reports no latency must not inherit the previous one's.
            (None, None),
        ] {
            let mut reopened = AudioRenderer::new(queue.clone(), 44_100, 2);
            if let Some(latency) = latency {
                reopened.note_playback_latency(latency);
            }
            reopened.render(&mut [0.0; 882]);
            assert_eq!(
                tap.read(&mut played),
                TapRead::StreamChanged {
                    sample_rate: 44_100
                }
            );
            assert_eq!(tap.playback_latency(), expected);
            queue.push_samples([0.25, 0.25].repeat(480)).unwrap();
            reopened.render(&mut [0.0; 882]);
            assert_eq!(tap.read(&mut played), TapRead::Samples);
            assert_eq!(played.len(), 441, "nothing of the dead stream is left");
            assert!(played.iter().all(|sample| (sample - 0.25).abs() < 1e-6));
            played.clear();
            queue.clear().unwrap();
        }
    }

    #[cfg(feature = "voice-processing")]
    #[test]
    fn far_end_tap_overflow_reports_a_gap_and_realigns_on_current_playback() {
        let queue = AudioQueue::default();
        let mut tap = queue.attach_far_end_tap();
        let mut renderer = renderer(&queue).with_target_occupancy_frames(0);
        let mut played = Vec::new();
        renderer.render(&mut [0.0; 960]);
        assert_eq!(
            tap.read(&mut played),
            TapRead::StreamChanged {
                sample_rate: 48_000
            }
        );
        // The reader stalls for longer than the tap ring holds.
        for _ in 0..TAP_RING_SAMPLES / 480 + 2 {
            renderer.render(&mut [0.0; 960]);
        }
        assert!(tap.dropped_samples() > 0);
        assert_eq!(tap.read(&mut played), TapRead::Gap);
        assert!(played.is_empty(), "the stale backlog is discarded");
        queue.push_samples([0.25, 0.25].repeat(480)).unwrap();
        renderer.render(&mut [0.0; 960]);
        assert_eq!(tap.read(&mut played), TapRead::Samples);
        assert_eq!(played.len(), 480, "only what played after the gap");
        assert!(played.iter().all(|sample| (sample - 0.25).abs() < 1e-6));
        assert_eq!(tap.read(&mut played), TapRead::Samples);
        assert_eq!(played.len(), 480, "no second gap without new drops");
    }

    #[cfg(feature = "voice-processing")]
    #[test]
    fn abandoned_far_end_tap_is_freed_off_the_render_thread() {
        let queue = AudioQueue::default();
        let mut renderer = renderer(&queue);
        let tap = queue.attach_far_end_tap();
        renderer.render(&mut [0.0; 960]);
        drop(tap);
        renderer.render(&mut [0.0; 960]);
        assert!(!queue.inner.tap.retired.load(Ordering::Acquire).is_null());
        let mut tap = queue.attach_far_end_tap();
        assert!(queue.inner.tap.retired.load(Ordering::Acquire).is_null());
        renderer.render(&mut [0.0; 960]);
        assert_eq!(
            tap.read(&mut Vec::new()),
            TapRead::StreamChanged {
                sample_rate: 48_000
            }
        );
    }

    #[test]
    fn ring_cache_line_padding_separates_producer_and_consumer_atomics() {
        let queue = AudioQueue::default();
        let reserve_addr = (&*queue.inner.reserve as *const AtomicU64) as usize;
        let read_addr = (&*queue.inner.read as *const AtomicU64) as usize;
        let gain_addr = (&*queue.inner.gain as *const AtomicU32) as usize;
        assert_eq!(reserve_addr % 64, 0);
        assert_eq!(read_addr % 64, 0);
        assert_eq!(gain_addr % 64, 0);
        assert!(read_addr.abs_diff(reserve_addr) >= 64);
        assert!(gain_addr.abs_diff(read_addr) >= 64);
    }

    #[test]
    fn pop_frames_matches_pop_frame_across_wraparound_and_partial_drain() {
        let queue_batched = AudioQueue::default();
        let queue_single = AudioQueue::default();
        queue_batched.set_volume(0.5).unwrap();
        queue_single.set_volume(0.5).unwrap();

        // Push & drain enough frames to wrap past RING_SLOTS multiple times.
        for round in 0..40u32 {
            let mut packet = Vec::with_capacity(960);
            for i in 0..480u32 {
                let v = ((round * 480 + i) as f32) * 1e-4;
                packet.push(v);
                packet.push(-v);
            }
            queue_batched.push_samples(packet.iter().copied()).unwrap();
            queue_single.push_samples(packet.iter().copied()).unwrap();

            let mut out_batch = [[0.0f32; 2]; 256];
            let mut drained = Vec::with_capacity(480);
            loop {
                let n = queue_batched.inner.pop_frames(&mut out_batch);
                if n == 0 {
                    break;
                }
                drained.extend_from_slice(&out_batch[..n]);
            }
            assert_eq!(drained.len(), 480);
            for expected in drained {
                assert_eq!(queue_single.inner.pop_frame(), Some(expected));
            }
            assert_eq!(queue_single.inner.pop_frame(), None);
        }
        // Empty slice returns 0 cleanly.
        assert_eq!(queue_batched.inner.pop_frames(&mut []), 0);
    }

    #[test]
    fn push_samples_overflow_and_non_finite_rejection_remain_atomic() {
        let queue = AudioQueue::default();
        // Oversized valid iterator (> AUDIO_QUEUE_CAPACITY) keeps newest tail and counts drops.
        let oversized: Vec<f32> = (0..(AUDIO_QUEUE_CAPACITY + 200))
            .map(|i| (i as f32) * 0.0001)
            .collect();
        queue.push_samples(oversized.iter().copied()).unwrap();
        assert_eq!(queue.queued_samples().unwrap(), AUDIO_QUEUE_CAPACITY);
        assert_eq!(queue.dropped_samples(), 200);

        // Non-finite sample late in an oversized stream must reject without mutating queue.
        let mut poisoned = oversized;
        let last = poisoned.len() - 1;
        poisoned[last] = f32::NAN;
        assert!(matches!(
            queue.push_samples(poisoned),
            Err(AudioError::NonFinitePcm)
        ));
        assert_eq!(queue.queued_samples().unwrap(), AUDIO_QUEUE_CAPACITY);
        assert_eq!(queue.dropped_samples(), 200);

        // Odd sample count must reject without mutating queue.
        assert!(matches!(
            queue.push_samples([0.1, 0.2, 0.3]),
            Err(AudioError::MisalignedSamples)
        ));
        assert_eq!(queue.queued_samples().unwrap(), AUDIO_QUEUE_CAPACITY);
    }

    #[test]
    fn pop_frames_concurrent_producer_overflow_stays_finite_and_in_bounds() {
        let queue = AudioQueue::default();
        let producer_q = queue.clone();
        let done = Arc::new(AtomicBool::new(false));
        let done_p = Arc::clone(&done);
        let producer = std::thread::spawn(move || {
            let packet = vec![0.25f32; 960];
            for _ in 0..2_000 {
                producer_q.push_samples(packet.iter().copied()).unwrap();
            }
            done_p.store(true, Ordering::Release);
        });

        let mut batch = [[0.0f32; 2]; 256];
        let mut popped_total = 0usize;
        while !done.load(Ordering::Acquire) || queue.queued_samples().unwrap() > 0 {
            let n = queue.inner.pop_frames(&mut batch);
            for &[l, r] in &batch[..n] {
                assert!(l.is_finite() && r.is_finite());
                assert!((l - 0.25).abs() < 1e-6 && (r - 0.25).abs() < 1e-6);
            }
            popped_total += n;
            if n == 0 {
                std::thread::yield_now();
            }
        }
        producer.join().unwrap();
        assert!(popped_total > 0);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_audio_queue_push_and_batched_pop() {
        const PACKETS: usize = 20_000;
        let queue = AudioQueue::default();
        let packet: Vec<f32> = (0..960).map(|i| ((i as f32) * 0.02).sin() * 0.5).collect();

        // Benchmark pre-sized push_samples + batched pop_frames (256-frame callbacks).
        let mut batch = [[0.0f32; 2]; RENDER_BATCH_FRAMES];
        let mut total_frames = 0usize;
        let t_batched = std::time::Instant::now();
        for _ in 0..PACKETS {
            queue.push_samples(packet.iter().copied()).unwrap();
            loop {
                let n = queue.inner.pop_frames(&mut batch);
                if n == 0 {
                    break;
                }
                total_frames += n;
            }
        }
        let batched_ms = t_batched.elapsed().as_secs_f64() * 1000.0;

        // Compare against per-frame pop_frame baseline over identical packet stream.
        let mut single_frames = 0usize;
        let t_single = std::time::Instant::now();
        for _ in 0..PACKETS {
            queue.push_samples(packet.iter().copied()).unwrap();
            while queue.inner.pop_frame().is_some() {
                single_frames += 1;
            }
        }
        let single_ms = t_single.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(total_frames, single_frames);
        println!(
            "10WH_BENCH ferryx-rd-render audio_queue_batched_pop packets={PACKETS} frames={total_frames} batched_ms={batched_ms:.2} single_ms={single_ms:.2}"
        );
    }
}
