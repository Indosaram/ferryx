use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    time::{Duration, Instant},
};

use ferryx_rd_proto::{
    CursorShape, CursorUpdate, FrameChunk, FrameChunkRef, FrameHeader, MAX_CHUNKS_PER_FRAME,
    MAX_FRAME_BYTES,
};
use thiserror::Error;

#[path = "media_recovery.rs"]
mod recovery;

/// Half of the u32 serial-number ring: wrapping distances below this mean "forward".
const SERIAL_HALF_RANGE: u32 = 1 << 31;
const MAX_ORPHAN_FRAMES: usize = 16;
const MAX_INCOMPLETE_FRAMES: usize = 16;
const MAX_LOSS_SAMPLES: usize = 4096;
const ASSEMBLY_TIMEOUT: Duration = Duration::from_secs(1);
const LOSS_WINDOW: Duration = Duration::from_secs(5);
/// Congestion signals (chunk loss, frame-gap loss for ABR) look back only this
/// far so the controller reacts within a few hundred ms and stops seeing an
/// episode about a second after it ends.
const CONGESTION_WINDOW: Duration = Duration::from_secs(1);
/// An in-flight assembly this old with holes counts its missing chunks as
/// lost (provisionally) instead of waiting for the 1 s assembly timeout.
const REORDER_GRACE: Duration = Duration::from_millis(100);
/// Delay-gradient regression window and minimum evidence.
const DELAY_WINDOW: Duration = Duration::from_secs(1);
const MAX_DELAY_SAMPLES: usize = 512;
const MIN_DELAY_SAMPLES: usize = 5;
const MIN_DELAY_SPAN: Duration = Duration::from_millis(200);
/// No new frame for this long means the host stopped sending: it skips unchanged pictures.
const VIDEO_IDLE_AFTER: Duration = Duration::from_millis(250);
/// A still screen is followed by two refinement frames, so only the third frame after a
/// silence, or a keyframe (the host wakes with one), shows that the screen moves again.
const ACTIVE_STREAK: u8 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledFrame {
    pub header: FrameHeader,
    pub data: Vec<u8>,
    pub timestamp_ms: u32,
}

/// Contiguous pre-allocated chunk storage for uniform-stride video frames with
/// automatic fallback to indexed slots for variable-size synthetic chunks.
#[derive(Debug)]
pub(super) enum ChunkStorage {
    Empty,
    Flat {
        buffer: Vec<u8>,
        chunk_stride: usize,
        last_chunk_len: usize,
        total_chunks: u16,
        received_bits: Vec<u64>,
        received_chunks: u16,
    },
    Slots {
        slots: Vec<Option<Vec<u8>>>,
        received_chunks: u16,
    },
}

impl ChunkStorage {
    #[inline]
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Flat {
                received_chunks, ..
            }
            | Self::Slots {
                received_chunks, ..
            } => usize::from(*received_chunks),
        }
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub(super) fn contains_key(&self, index: &u16) -> bool {
        let idx = *index;
        match self {
            Self::Empty => false,
            Self::Flat {
                total_chunks,
                received_bits,
                ..
            } => {
                idx < *total_chunks
                    && (received_bits[usize::from(idx >> 6)] & (1_u64 << (idx & 63))) != 0
            }
            Self::Slots { slots, .. } => slots.get(usize::from(idx)).is_some_and(Option::is_some),
        }
    }

    #[inline]
    pub(super) fn get(&self, index: &u16) -> Option<&[u8]> {
        let idx = *index;
        match self {
            Self::Empty => None,
            Self::Flat {
                buffer,
                chunk_stride,
                last_chunk_len,
                total_chunks,
                received_bits,
                ..
            } => {
                if idx >= *total_chunks
                    || (received_bits[usize::from(idx >> 6)] & (1_u64 << (idx & 63))) == 0
                {
                    return None;
                }
                let start = usize::from(idx) * *chunk_stride;
                let len = if idx + 1 == *total_chunks {
                    *last_chunk_len
                } else {
                    *chunk_stride
                };
                Some(&buffer[start..start + len])
            }
            Self::Slots { slots, .. } => slots.get(usize::from(idx)).and_then(Option::as_deref),
        }
    }

    pub(super) fn insert_slice(&mut self, index: u16, data: &[u8], header: &FrameHeader) -> bool {
        if self.contains_key(&index) {
            return false;
        }
        let total_chunks = header.total_chunks;
        let total_size = header.total_size as usize;
        match self {
            Self::Empty => {
                if total_chunks == 1 && data.len() == total_size {
                    *self = Self::Flat {
                        buffer: data.to_vec(),
                        chunk_stride: total_size,
                        last_chunk_len: total_size,
                        total_chunks: 1,
                        received_bits: vec![1_u64],
                        received_chunks: 1,
                    };
                    return true;
                }
                if total_chunks > 1 && index + 1 < total_chunks && !data.is_empty() {
                    let stride = data.len();
                    if let Some(prefix) = (usize::from(total_chunks) - 1).checked_mul(stride) {
                        if prefix < total_size && total_size - prefix <= stride {
                            let mut buffer = vec![0_u8; total_size];
                            let start = usize::from(index) * stride;
                            buffer[start..start + stride].copy_from_slice(data);
                            let mut received_bits =
                                vec![0_u64; usize::from(total_chunks).div_ceil(64)];
                            received_bits[usize::from(index >> 6)] |= 1_u64 << (index & 63);
                            *self = Self::Flat {
                                buffer,
                                chunk_stride: stride,
                                last_chunk_len: total_size - prefix,
                                total_chunks,
                                received_bits,
                                received_chunks: 1,
                            };
                            return true;
                        }
                    }
                }
                let mut slots = vec![None; usize::from(total_chunks)];
                slots[usize::from(index)] = Some(data.to_vec());
                *self = Self::Slots {
                    slots,
                    received_chunks: 1,
                };
                true
            }
            Self::Flat {
                buffer,
                chunk_stride,
                last_chunk_len,
                total_chunks,
                received_bits,
                received_chunks,
            } => {
                let expected_len = if index + 1 == *total_chunks {
                    *last_chunk_len
                } else {
                    *chunk_stride
                };
                if data.len() == expected_len {
                    let start = usize::from(index) * *chunk_stride;
                    buffer[start..start + expected_len].copy_from_slice(data);
                    received_bits[usize::from(index >> 6)] |= 1_u64 << (index & 63);
                    *received_chunks += 1;
                    return true;
                }
                // Demote to variable-length slots when a chunk breaks uniform stride.
                let mut slots = vec![None; usize::from(*total_chunks)];
                for i in 0..*total_chunks {
                    if (received_bits[usize::from(i >> 6)] & (1_u64 << (i & 63))) != 0 {
                        let s = usize::from(i) * *chunk_stride;
                        let l = if i + 1 == *total_chunks {
                            *last_chunk_len
                        } else {
                            *chunk_stride
                        };
                        slots[usize::from(i)] = Some(buffer[s..s + l].to_vec());
                    }
                }
                slots[usize::from(index)] = Some(data.to_vec());
                let new_count = *received_chunks + 1;
                *self = Self::Slots {
                    slots,
                    received_chunks: new_count,
                };
                true
            }
            Self::Slots {
                slots,
                received_chunks,
            } => {
                slots[usize::from(index)] = Some(data.to_vec());
                *received_chunks += 1;
                true
            }
        }
    }

    fn into_vec(self, total_chunks: u16, total_size: usize) -> Result<Vec<u8>, MediaAssemblyError> {
        match self {
            Self::Empty => Err(MediaAssemblyError::SizeMismatch),
            Self::Flat { buffer, .. } => Ok(buffer),
            Self::Slots { mut slots, .. } => {
                let mut data = Vec::with_capacity(total_size);
                for index in 0..usize::from(total_chunks) {
                    let chunk = slots
                        .get_mut(index)
                        .and_then(Option::take)
                        .ok_or(MediaAssemblyError::SizeMismatch)?;
                    data.extend_from_slice(&chunk);
                }
                Ok(data)
            }
        }
    }
}

#[derive(Debug)]
struct FrameAssembly {
    header: FrameHeader,
    chunks: ChunkStorage,
    started: Instant,
    timestamp_ms: u32,
    payload_bytes: usize,
    parity: BTreeMap<u16, ferryx_rd_proto::FrameParity>,
    /// Stripe count of the first retained parity; fixed for the frame even
    /// after completed stripes drop their parity.
    parity_count: Option<u16>,
    recovered: u64,
    nack_at: Option<Instant>,
    nack_count: u8,
}

#[derive(Debug)]
struct OrphanAssembly {
    chunks: BTreeMap<u16, Vec<u8>>,
    started: Instant,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MediaAssemblyError {
    #[error("frame header exceeds protocol caps")]
    InvalidHeader,
    #[error("frame chunk index is outside the declared frame")]
    InvalidChunkIndex,
    #[error("assembled frame size differs from its header")]
    SizeMismatch,
}

#[derive(Debug, Default)]
pub struct FrameAssembler {
    trace: crate::ReceiverTrace,
    frames: HashMap<u32, FrameAssembly>,
    orphans: HashMap<u32, OrphanAssembly>,
    earliest_expiry: Option<Instant>,
    expected_frame_id: Option<u32>,
    recent_loss: VecDeque<(Instant, u64, u64)>,
    /// (when, missing chunks, declared chunks) per finished or abandoned frame.
    recent_chunk_loss: VecDeque<(Instant, u64, u64)>,
    /// (header arrival, relative one-way delay ms) per new frame header.
    delay_samples: VecDeque<(Instant, f64)>,
    /// Arrival instant and sender timestamp anchoring relative delays.
    delay_base: Option<(Instant, u32)>,
    completed_frames: u64,
    completed_started_at: Option<Instant>,
    last_header_at: Option<Instant>,
    /// Frames since the last silence, up to [`ACTIVE_STREAK`].
    header_streak: u8,
}

/// Serial-number ordering on the u32 frame-id ring: is `a` at or after `b`?
fn serial_not_before(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) < SERIAL_HALF_RANGE
}

/// Admits chunks into an assembly, rejecting anything outside the declared
/// frame or past the declared payload size: headerless chunks and retransmits
/// must never push a single assembly past its per-frame bounds.
fn admit_chunks(
    chunks: &mut ChunkStorage,
    payload_bytes: &mut usize,
    incoming: BTreeMap<u16, Vec<u8>>,
    header: &FrameHeader,
) {
    for (index, data) in incoming {
        if index >= header.total_chunks
            || chunks.contains_key(&index)
            || *payload_bytes + data.len() > header.total_size as usize
        {
            continue;
        }
        if chunks.insert_slice(index, &data, header) {
            *payload_bytes += data.len();
        }
    }
}

impl FrameAssembler {
    pub fn set_receiver_trace(&mut self, trace: crate::ReceiverTrace) {
        self.trace = trace;
    }
    pub fn push_header(
        &mut self,
        header: FrameHeader,
        timestamp_ms: u32,
        now: Instant,
    ) -> Result<Option<AssembledFrame>, MediaAssemblyError> {
        self.completed_started_at = None;
        if header.total_chunks == 0
            || header.total_chunks > MAX_CHUNKS_PER_FRAME
            || header.total_size == 0
            || header.total_size > MAX_FRAME_BYTES
        {
            Self::trace_frame(
                &self.trace,
                now,
                header.frame_id,
                crate::ReceiverTraceEvent::AssemblyInvalid,
            );
            return Err(MediaAssemblyError::InvalidHeader);
        }
        self.maybe_expire(now);
        self.track_loss(header.frame_id, now);
        if header.is_key_frame {
            let mut abandoned = Vec::new();
            self.frames.retain(|frame_id, assembly| {
                let keep =
                    serial_not_before(*frame_id, header.frame_id) || Self::complete(assembly);
                if !keep {
                    abandoned.push(Self::missing_chunks(assembly));
                    Self::trace_frame(
                        &self.trace,
                        now,
                        *frame_id,
                        crate::ReceiverTraceEvent::AssemblyKeyframe,
                    );
                }
                keep
            });
            for (missing, total) in abandoned {
                self.record_chunk_loss(now, missing, total);
            }
        }
        let frame_id = header.frame_id;
        let (chunks, started) = self.orphans.remove(&frame_id).map_or_else(
            || (BTreeMap::new(), now),
            |orphan| (orphan.chunks, orphan.started),
        );
        // A retransmitted header must not discard chunks already collected for
        // this frame: replacing the assembly with an empty map means a frame
        // whose header arrives twice mid-stream can never complete. An
        // identical header is idempotent and refreshes only its metadata; a
        // conflicting header cannot be trusted to describe the in-progress
        // assembly and is rejected outright.
        if let Some(existing) = self.frames.get_mut(&frame_id) {
            if existing.header != header {
                Self::trace_frame(
                    &self.trace,
                    now,
                    frame_id,
                    crate::ReceiverTraceEvent::AssemblyInvalid,
                );
                return Ok(None);
            }
            existing.started = existing.started.min(started);
            existing.timestamp_ms = timestamp_ms;
            admit_chunks(
                &mut existing.chunks,
                &mut existing.payload_bytes,
                chunks,
                &existing.header,
            );
            let min_started = existing.started;
            self.note_expiry(min_started);
        } else {
            // Delay is sampled from the header's sender timestamp at header
            // arrival, independent of how the fragment burst is spaced.
            // Nothing the viewer does later (decoder queue, presentation hold) is in it, so a
            // slow viewer cannot look like a congested path.
            self.record_delay(now, timestamp_ms);
            self.record_activity(now, header.is_key_frame);
            let mut payload_bytes = 0;
            let mut admitted = ChunkStorage::Empty;
            admit_chunks(&mut admitted, &mut payload_bytes, chunks, &header);
            let assembly = FrameAssembly {
                header,
                chunks: admitted,
                started,
                timestamp_ms,
                payload_bytes,
                parity: BTreeMap::new(),
                parity_count: None,
                recovered: 0,
                nack_at: None,
                nack_count: 0,
            };
            self.frames.insert(frame_id, assembly);
            self.note_expiry(started);
        }
        self.repair(frame_id, None);
        let completed = self.finish_if_complete(frame_id, now)?;
        if self.frames.len() > MAX_INCOMPLETE_FRAMES {
            let oldest = self
                .frames
                .iter()
                .min_by_key(|(id, assembly)| (assembly.started, **id))
                .map(|(&id, _)| id)
                .expect("over-capacity frame map is nonempty");
            if let Some(evicted) = self.frames.remove(&oldest) {
                let (missing, total) = Self::missing_chunks(&evicted);
                self.record_chunk_loss(now, missing, total);
            }
            Self::trace_frame(
                &self.trace,
                now,
                oldest,
                crate::ReceiverTraceEvent::AssemblyCapacity,
            );
        }
        Ok(completed)
    }

    pub fn push_chunk(
        &mut self,
        chunk: FrameChunk,
        now: Instant,
    ) -> Result<Option<AssembledFrame>, MediaAssemblyError> {
        self.push_chunk_ref(
            FrameChunkRef {
                frame_id: chunk.frame_id,
                chunk_index: chunk.chunk_index,
                data: &chunk.data,
            },
            now,
        )
    }

    /// Zero-allocation hot path for borrowed [`FrameChunkRef`] slices decoded
    /// directly from a UDP datagram via [`FrameChunk::decode_ref`].
    pub fn push_chunk_ref(
        &mut self,
        chunk: FrameChunkRef<'_>,
        now: Instant,
    ) -> Result<Option<AssembledFrame>, MediaAssemblyError> {
        self.completed_started_at = None;
        self.maybe_expire(now);
        if let Some(assembly) = self.frames.get_mut(&chunk.frame_id) {
            if chunk.chunk_index >= assembly.header.total_chunks {
                Self::trace_frame(
                    &self.trace,
                    now,
                    chunk.frame_id,
                    crate::ReceiverTraceEvent::AssemblyInvalid,
                );
                return Err(MediaAssemblyError::InvalidChunkIndex);
            }
            if !assembly.chunks.contains_key(&chunk.chunk_index) {
                if assembly.payload_bytes + chunk.data.len() > assembly.header.total_size as usize {
                    Self::trace_frame(
                        &self.trace,
                        now,
                        chunk.frame_id,
                        crate::ReceiverTraceEvent::AssemblyInvalid,
                    );
                    return Ok(None);
                }
                if assembly
                    .chunks
                    .insert_slice(chunk.chunk_index, chunk.data, &assembly.header)
                {
                    assembly.payload_bytes += chunk.data.len();
                }
            }
            // Only this chunk's stripe can have changed; every other stripe
            // was already checked when its own inputs last arrived.
            let stripe = assembly.parity_count.map(|count| chunk.chunk_index % count);
            if let Some(stripe) = stripe {
                self.repair(chunk.frame_id, Some(stripe));
            }
            return self.finish_if_complete(chunk.frame_id, now);
        }

        if self.orphans.len() >= MAX_ORPHAN_FRAMES && !self.orphans.contains_key(&chunk.frame_id) {
            Self::trace_frame(
                &self.trace,
                now,
                chunk.frame_id,
                crate::ReceiverTraceEvent::AssemblyCapacity,
            );
            return Ok(None);
        }
        if chunk.chunk_index >= MAX_CHUNKS_PER_FRAME {
            Self::trace_frame(
                &self.trace,
                now,
                chunk.frame_id,
                crate::ReceiverTraceEvent::AssemblyInvalid,
            );
            return Ok(None);
        }
        let is_new_orphan = !self.orphans.contains_key(&chunk.frame_id);
        if is_new_orphan {
            self.note_expiry(now);
        }
        let orphan = self
            .orphans
            .entry(chunk.frame_id)
            .or_insert_with(|| OrphanAssembly {
                chunks: BTreeMap::new(),
                started: now,
            });
        if orphan.chunks.len() >= MAX_CHUNKS_PER_FRAME as usize {
            self.orphans.remove(&chunk.frame_id);
            Self::trace_frame(
                &self.trace,
                now,
                chunk.frame_id,
                crate::ReceiverTraceEvent::AssemblyCapacity,
            );
            return Ok(None);
        }
        orphan
            .chunks
            .entry(chunk.chunk_index)
            .or_insert_with(|| chunk.data.to_vec());
        Ok(None)
    }

    pub fn loss_ratio(&mut self, now: Instant) -> f64 {
        self.trim_loss(now);
        let (lost, total) = self.recent_loss.iter().fold(
            (0_u64, 0_u64),
            |(lost, total), (_, entry_lost, entry_total)| (lost + entry_lost, total + entry_total),
        );
        if total == 0 {
            0.0
        } else {
            lost as f64 / total as f64
        }
    }

    /// Fraction of declared chunks that never arrived over the last 1 s:
    /// frames that completed or were abandoned (timeout, keyframe flush,
    /// capacity), plus in-flight assemblies older than a 100 ms reorder grace
    /// whose holes count provisionally until they fill. `0.0` without evidence.
    pub fn chunk_loss_ratio(&mut self, now: Instant) -> f64 {
        Self::trim_window(&mut self.recent_chunk_loss, now);
        let (mut missing, mut total) =
            Self::window_sums(&self.recent_chunk_loss, now, CONGESTION_WINDOW);
        for assembly in self.frames.values() {
            if now.saturating_duration_since(assembly.started) >= REORDER_GRACE {
                let (frame_missing, frame_total) = Self::missing_chunks(assembly);
                missing += frame_missing;
                total += frame_total;
            }
        }
        Self::ratio(missing, total)
    }

    /// ABR `loss_ratio` input: worst of frame-gap loss and chunk loss, both
    /// over the 1 s congestion window (unlike [`Self::loss_ratio`], which
    /// keeps its 5 s telemetry window).
    pub fn congestion_loss_ratio(&mut self, now: Instant) -> f64 {
        self.trim_loss(now);
        let (lost, total) = Self::window_sums(&self.recent_loss, now, CONGESTION_WINDOW);
        Self::ratio(lost, total).max(self.chunk_loss_ratio(now))
    }

    /// Least-squares slope of relative one-way delay (first-chunk arrival
    /// minus sender `timestamp_ms`) over completed frames in the last second,
    /// in milliseconds per second. Positive means queues are building. `0.0`
    /// until at least 5 samples spanning 200 ms exist.
    pub fn delay_gradient_ms_per_s(&mut self, now: Instant) -> f64 {
        while self.delay_samples.len() > MAX_DELAY_SAMPLES
            || self
                .delay_samples
                .front()
                .is_some_and(|(at, _)| now.saturating_duration_since(*at) > DELAY_WINDOW)
        {
            self.delay_samples.pop_front();
        }
        let (Some(&(first, _)), Some(&(last, _))) =
            (self.delay_samples.front(), self.delay_samples.back())
        else {
            return 0.0;
        };
        if self.delay_samples.len() < MIN_DELAY_SAMPLES
            || last.saturating_duration_since(first) < MIN_DELAY_SPAN
        {
            return 0.0;
        }
        let n = self.delay_samples.len() as f64;
        let xs = |at: Instant| at.saturating_duration_since(first).as_secs_f64();
        let (sx, sy) = self
            .delay_samples
            .iter()
            .fold((0.0, 0.0), |(sx, sy), &(at, d)| (sx + xs(at), sy + d));
        let (mx, my) = (sx / n, sy / n);
        let (cov, var) = self
            .delay_samples
            .iter()
            .fold((0.0, 0.0), |(c, v), &(at, d)| {
                let dx = xs(at) - mx;
                (c + dx * (d - my), v + dx * dx)
            });
        if var <= f64::EPSILON {
            0.0
        } else {
            cov / var
        }
    }

    fn record_activity(&mut self, now: Instant, is_key_frame: bool) {
        if self.silent(now) {
            self.header_streak = 0;
        }
        self.header_streak = if is_key_frame {
            ACTIVE_STREAK
        } else {
            (self.header_streak + 1).min(ACTIVE_STREAK)
        };
        self.last_header_at = Some(now);
    }

    fn silent(&self, now: Instant) -> bool {
        self.last_header_at
            .is_some_and(|at| now.saturating_duration_since(at) >= VIDEO_IDLE_AFTER)
    }

    /// The host has stopped sending video, or sends only the refinement frames of a still
    /// screen. `false` before the first frame, when nothing is known yet.
    pub fn video_idle(&self, now: Instant) -> bool {
        self.last_header_at.is_some()
            && (self.header_streak < ACTIVE_STREAK || self.silent(now))
    }

    pub fn completed_frames(&self) -> u64 {
        self.completed_frames
    }

    pub(crate) fn take_completed_started_at(&mut self) -> Option<Instant> {
        self.completed_started_at.take()
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.orphans.clear();
        self.earliest_expiry = None;
        self.expected_frame_id = None;
        self.recent_loss.clear();
        self.recent_chunk_loss.clear();
        self.delay_samples.clear();
        self.delay_base = None;
        self.completed_frames = 0;
        self.completed_started_at = None;
        self.last_header_at = None;
        self.header_streak = 0;
    }

    #[inline]
    fn note_expiry(&mut self, started: Instant) {
        let deadline = started + ASSEMBLY_TIMEOUT;
        self.earliest_expiry = Some(
            self.earliest_expiry
                .map_or(deadline, |current| current.min(deadline)),
        );
    }

    #[inline]
    pub(super) fn maybe_expire(&mut self, now: Instant) {
        if self.earliest_expiry.is_some_and(|deadline| now >= deadline) {
            self.expire(now);
        }
    }

    fn finish_if_complete(
        &mut self,
        frame_id: u32,
        now: Instant,
    ) -> Result<Option<AssembledFrame>, MediaAssemblyError> {
        let Some(assembly) = self.frames.get(&frame_id) else {
            return Ok(None);
        };
        if !Self::complete(assembly) {
            return Ok(None);
        }
        let assembly = self.frames.remove(&frame_id).expect("frame existed above");
        if self.frames.is_empty() && self.orphans.is_empty() {
            self.earliest_expiry = None;
        }
        let data = assembly.chunks.into_vec(
            assembly.header.total_chunks,
            assembly.header.total_size as usize,
        )?;
        if data.len() != assembly.header.total_size as usize {
            Self::trace_frame(
                &self.trace,
                now,
                frame_id,
                crate::ReceiverTraceEvent::AssemblyInvalid,
            );
            return Err(MediaAssemblyError::SizeMismatch);
        }
        self.completed_frames += 1;
        let total = u64::from(assembly.header.total_chunks);
        self.record_chunk_loss(now, assembly.recovered, total);
        Self::trace_frame(
            &self.trace,
            now,
            frame_id,
            crate::ReceiverTraceEvent::AssemblyComplete,
        );
        self.completed_started_at = Some(assembly.started);
        Ok(Some(AssembledFrame {
            header: assembly.header,
            data,
            timestamp_ms: assembly.timestamp_ms,
        }))
    }

    fn complete(assembly: &FrameAssembly) -> bool {
        assembly.chunks.len() == assembly.header.total_chunks as usize
    }

    fn expire(&mut self, now: Instant) {
        let mut abandoned = Vec::new();
        self.frames.retain(|id, assembly| {
            let keep = now.saturating_duration_since(assembly.started) < ASSEMBLY_TIMEOUT;
            if !keep {
                abandoned.push(Self::missing_chunks(assembly));
                Self::trace_frame(
                    &self.trace,
                    now,
                    *id,
                    crate::ReceiverTraceEvent::AssemblyTimeout,
                );
            }
            keep
        });
        for (missing, total) in abandoned {
            self.record_chunk_loss(now, missing, total);
        }
        self.orphans.retain(|id, orphan| {
            let keep = now.saturating_duration_since(orphan.started) < ASSEMBLY_TIMEOUT;
            if !keep {
                Self::trace_frame(
                    &self.trace,
                    now,
                    *id,
                    crate::ReceiverTraceEvent::AssemblyTimeout,
                );
            }
            keep
        });
        self.earliest_expiry = self
            .frames
            .values()
            .map(|assembly| assembly.started + ASSEMBLY_TIMEOUT)
            .chain(
                self.orphans
                    .values()
                    .map(|orphan| orphan.started + ASSEMBLY_TIMEOUT),
            )
            .min();
    }

    fn missing_chunks(assembly: &FrameAssembly) -> (u64, u64) {
        let total = u64::from(assembly.header.total_chunks);
        (total.saturating_sub(assembly.chunks.len() as u64), total)
    }

    fn record_chunk_loss(&mut self, now: Instant, missing: u64, total: u64) {
        self.recent_chunk_loss.push_back((now, missing, total));
        Self::trim_window(&mut self.recent_chunk_loss, now);
    }

    fn record_delay(&mut self, arrived: Instant, timestamp_ms: u32) {
        let (base_arrival, base_ts) = *self.delay_base.get_or_insert((arrived, timestamp_ms));
        // Integrate adjacent deltas, rebasing every sample. Sender wrap and
        // sessions longer than half the u32 timestamp ring remain continuous.
        let previous_delay = self.delay_samples.back().map_or(0.0, |(_, delay)| *delay);
        let receiver_ms = if arrived >= base_arrival {
            arrived.duration_since(base_arrival).as_secs_f64() * 1000.0
        } else {
            -(base_arrival.duration_since(arrived).as_secs_f64() * 1000.0)
        };
        let sender_ms = f64::from(timestamp_ms.wrapping_sub(base_ts) as i32);
        self.delay_samples
            .push_back((arrived, previous_delay + receiver_ms - sender_ms));
        self.delay_base = Some((arrived, timestamp_ms));
        if self.delay_samples.len() > MAX_DELAY_SAMPLES {
            self.delay_samples.pop_front();
        }
    }

    fn window_sums(
        window: &VecDeque<(Instant, u64, u64)>,
        now: Instant,
        span: Duration,
    ) -> (u64, u64) {
        window
            .iter()
            .rev()
            .take_while(|(at, _, _)| now.saturating_duration_since(*at) <= span)
            .fold((0, 0), |(a, b), (_, x, y)| (a + x, b + y))
    }

    fn ratio(part: u64, total: u64) -> f64 {
        if total == 0 {
            0.0
        } else {
            part as f64 / total as f64
        }
    }

    fn trim_window(window: &mut VecDeque<(Instant, u64, u64)>, now: Instant) {
        while window.len() > MAX_LOSS_SAMPLES
            || window
                .front()
                .is_some_and(|(at, _, _)| now.saturating_duration_since(*at) > LOSS_WINDOW)
        {
            window.pop_front();
        }
    }

    fn trace_frame(
        trace: &crate::ReceiverTrace,
        now: Instant,
        id: u32,
        event: crate::ReceiverTraceEvent,
    ) {
        let mut record = crate::ReceiverTraceRecord::new(event);
        record.frame = Some(id);
        trace.record(now, record);
    }

    fn track_loss(&mut self, frame_id: u32, now: Instant) {
        // Only forward serial progress counts a gap; reordered or wrapped IDs
        // are retransmissions, not losses.
        let lost =
            self.expected_frame_id
                .map_or(0, |expected| match frame_id.wrapping_sub(expected) {
                    forward if forward < SERIAL_HALF_RANGE => forward as u64,
                    _ => 0,
                });
        self.recent_loss.push_back((now, lost, lost + 1));
        let successor = frame_id.wrapping_add(1);
        self.expected_frame_id = Some(match self.expected_frame_id {
            None => successor,
            Some(expected) => {
                if successor != expected && serial_not_before(successor, expected) {
                    successor
                } else {
                    expected
                }
            }
        });
        self.trim_loss(now);
    }

    fn trim_loss(&mut self, now: Instant) {
        Self::trim_window(&mut self.recent_loss, now);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CursorState {
    pub x: f32,
    pub y: f32,
    pub cursor_type: u8,
    /// Host cursor image id from `CURSOR_SHAPE`; 0 means no shape (legacy
    /// peer or not yet known), so the overlay draws its fallback arrow.
    #[serde(default)]
    pub shape_id: u32,
}

impl Default for CursorState {
    fn default() -> Self {
        Self {
            x: -1.0,
            y: -1.0,
            cursor_type: 0,
            shape_id: 0,
        }
    }
}

impl CursorState {
    pub fn update(&mut self, update: CursorUpdate) {
        self.update_with_shape(update, None);
    }

    pub fn update_with_shape(&mut self, update: CursorUpdate, shape_id: Option<u32>) {
        self.x = update.x.clamp(0.0, 1.0);
        self.y = update.y.clamp(0.0, 1.0);
        self.cursor_type = update.cursor_type;
        self.shape_id = shape_id.unwrap_or(0);
    }
}

/// Distinct host cursor images retained per session. Hosts reuse ids for
/// recurring shapes, so a small bound covers normal pointer churn while a
/// hostile peer can pin at most `MAX * 128 * 128 * 4` bytes.
pub const MAX_CURSOR_SHAPES: usize = 32;

/// Cursor images keyed by host shape id, evicting the least recently stored.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CursorShapeCache {
    shapes: VecDeque<CursorShape>,
}

impl CursorShapeCache {
    pub fn insert(&mut self, shape: CursorShape) {
        self.shapes.retain(|s| s.shape_id != shape.shape_id);
        if self.shapes.len() >= MAX_CURSOR_SHAPES {
            self.shapes.pop_front();
        }
        self.shapes.push_back(shape);
    }

    pub fn get(&self, shape_id: u32) -> Option<&CursorShape> {
        self.shapes.iter().find(|s| s.shape_id == shape_id)
    }

    pub fn len(&self) -> usize {
        self.shapes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.shapes.is_empty()
    }

    pub fn clear(&mut self) {
        self.shapes.clear();
    }
}

#[cfg(test)]
mod receiver_timing_tests {
    use super::*;

    fn header() -> FrameHeader {
        FrameHeader {
            frame_id: 1,
            width: 1,
            height: 1,
            is_key_frame: false,
            total_chunks: 2,
            total_size: 2,
        }
    }

    fn chunk(index: u16) -> FrameChunk {
        FrameChunk {
            frame_id: 1,
            chunk_index: index,
            data: vec![index as u8],
        }
    }

    #[test]
    fn frame_retention_bounds_header_bursts() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        for frame_id in 0..8192 {
            frames
                .push_header(
                    FrameHeader {
                        frame_id,
                        ..header()
                    },
                    42,
                    now + Duration::from_nanos(frame_id.into()),
                )
                .unwrap();
        }
        eprintln!(
            "8192 incomplete headers retain {} frames and {} loss samples",
            frames.frames.len(),
            frames.recent_loss.len()
        );
        assert!(
            frames.frames.len() <= 16,
            "incomplete frame state is unbounded"
        );
        assert!(
            frames.recent_loss.len() <= 4096,
            "header loss telemetry state is unbounded"
        );
        assert!(!frames.frames.contains_key(&0));
        assert!(frames.frames.contains_key(&8191));
        for index in 0..2 {
            let completed = frames
                .push_chunk(
                    FrameChunk {
                        frame_id: 8191,
                        ..chunk(index)
                    },
                    now + Duration::from_millis(1),
                )
                .unwrap();
            if index == 1 {
                assert_eq!(completed.unwrap().data, [0, 1]);
            } else {
                assert!(completed.is_none());
            }
        }
        frames.expire(now + ASSEMBLY_TIMEOUT + Duration::from_millis(1));
        assert!(frames.frames.is_empty());
    }

    #[test]
    fn frame_retention_duplicate_and_invalid_headers_preserve_other_frames() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        for frame_id in 0..16 {
            frames
                .push_header(
                    FrameHeader {
                        frame_id,
                        ..header()
                    },
                    42,
                    now + Duration::from_nanos(frame_id.into()),
                )
                .unwrap();
        }
        frames
            .push_header(
                FrameHeader {
                    frame_id: 15,
                    ..header()
                },
                99,
                now + Duration::from_millis(1),
            )
            .unwrap();
        assert!(frames
            .push_header(
                FrameHeader {
                    frame_id: 16,
                    total_chunks: 0,
                    ..header()
                },
                99,
                now + Duration::from_millis(1),
            )
            .is_err());
        assert_eq!(frames.frames.len(), 16);
        assert!(frames.frames.contains_key(&0));
        assert_eq!(frames.frames[&15].timestamp_ms, 99);
    }

    #[test]
    fn frame_retention_complete_orphans_preserve_pending_frames() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        for frame_id in 0..16 {
            frames
                .push_header(
                    FrameHeader {
                        frame_id,
                        ..header()
                    },
                    42,
                    now,
                )
                .unwrap();
        }
        for index in 0..2 {
            frames
                .push_chunk(
                    FrameChunk {
                        frame_id: 100,
                        ..chunk(index)
                    },
                    now,
                )
                .unwrap();
        }
        let completed = frames
            .push_header(
                FrameHeader {
                    frame_id: 100,
                    ..header()
                },
                42,
                now,
            )
            .unwrap()
            .unwrap();
        assert_eq!(completed.data, [0, 1]);
        assert_eq!(frames.frames.len(), 16);
        assert!(frames.frames.contains_key(&0));
    }

    #[test]
    fn receiver_assembly_keeps_first_orphan_and_one_shot_completion_start() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        frames.push_chunk(chunk(1), now).unwrap();
        frames
            .push_chunk(chunk(1), now + Duration::from_millis(10))
            .unwrap();
        frames
            .push_header(header(), 42, now + Duration::from_millis(20))
            .unwrap();
        assert_eq!(frames.take_completed_started_at(), None);
        let frame = frames
            .push_chunk(chunk(0), now + Duration::from_millis(30))
            .unwrap()
            .unwrap();
        assert_eq!(frame.data, [0, 1]);
        assert_eq!(frames.take_completed_started_at(), Some(now));
        assert_eq!(frames.take_completed_started_at(), None);
    }

    #[test]
    fn receiver_header_completion_and_failed_completion_do_not_leak_timing() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        frames.push_chunk(chunk(0), now).unwrap();
        frames
            .push_chunk(chunk(1), now + Duration::from_millis(10))
            .unwrap();
        assert!(frames
            .push_header(header(), 42, now + Duration::from_millis(20))
            .unwrap()
            .is_some());
        assert_eq!(frames.take_completed_started_at(), Some(now));
        frames.push_header(header(), 42, now).unwrap();
        frames.push_chunk(chunk(0), now).unwrap();
        let mut invalid = chunk(1);
        invalid.data.clear();
        assert_eq!(
            frames.push_chunk(invalid, now),
            Err(MediaAssemblyError::SizeMismatch)
        );
        assert_eq!(frames.take_completed_started_at(), None);
        frames.clear();
        assert_eq!(frames.take_completed_started_at(), None);
    }

    #[test]
    fn retransmitted_header_preserves_chunks_and_completes() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        frames.push_header(header(), 42, now).unwrap();
        frames
            .push_chunk(chunk(0), now + Duration::from_millis(1))
            .unwrap();
        // A repeated header mid-frame must not erase chunk 0.
        frames
            .push_header(header(), 42, now + Duration::from_millis(2))
            .unwrap();
        assert!(frames.frames[&1].chunks.contains_key(&0));
        let completed = frames
            .push_chunk(chunk(1), now + Duration::from_millis(3))
            .unwrap()
            .unwrap();
        assert_eq!(completed.data, [0, 1]);
    }

    #[test]
    fn conflicting_header_for_existing_frame_is_rejected() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        frames.push_header(header(), 42, now).unwrap();
        frames.push_chunk(chunk(0), now).unwrap();
        // A conflicting header for the same frame id cannot silently replace
        // the in-progress assembly.
        assert!(frames
            .push_header(
                FrameHeader {
                    total_chunks: 3,
                    total_size: 3,
                    ..header()
                },
                7,
                now + Duration::from_millis(1),
            )
            .unwrap()
            .is_none());
        assert_eq!(frames.frames[&1].header.total_chunks, 2);
        assert!(frames.frames[&1].chunks.contains_key(&0));
        // The frame still completes under its original header.
        let completed = frames
            .push_chunk(chunk(1), now + Duration::from_millis(2))
            .unwrap()
            .unwrap();
        assert_eq!(completed.header.total_chunks, 2);
        assert_eq!(completed.data, [0, 1]);
    }

    #[test]
    fn promotion_validates_orphan_indices_and_payload_budget() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        // Out-of-range orphan indices and an over-budget payload cannot join
        // the assembly once the header declares its real shape.
        for index in [2_u16, 3] {
            frames
                .push_chunk(
                    FrameChunk {
                        frame_id: 100,
                        chunk_index: index,
                        data: vec![index as u8; 2],
                    },
                    now,
                )
                .unwrap();
        }
        frames
            .push_header(
                FrameHeader {
                    frame_id: 100,
                    ..header()
                },
                42,
                now,
            )
            .unwrap();
        assert!(frames.frames[&100].chunks.is_empty());
        // The frame only completes with the genuine index set.
        for index in 0..2 {
            let completed = frames
                .push_chunk(
                    FrameChunk {
                        frame_id: 100,
                        chunk_index: index,
                        data: vec![index as u8],
                    },
                    now + Duration::from_millis(1),
                )
                .unwrap();
            if index == 1 {
                assert_eq!(completed.unwrap().data, [0, 1]);
            } else {
                assert!(completed.is_none());
            }
        }
    }

    #[test]
    fn chunks_past_the_declared_payload_size_are_not_retained() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        frames.push_header(header(), 42, now).unwrap();
        frames.push_chunk(chunk(0), now).unwrap();
        // header() declares two 1-byte chunks; oversized duplicates and new
        // chunks must not inflate the assembly past the declared size.
        let oversized = FrameChunk {
            frame_id: 1,
            chunk_index: 0,
            data: vec![9; 4],
        };
        let oversized_new = FrameChunk {
            frame_id: 1,
            chunk_index: 1,
            data: vec![9; 4],
        };
        frames.push_chunk(oversized, now).unwrap();
        frames.push_chunk(oversized_new, now).unwrap();
        assert_eq!(frames.frames[&1].payload_bytes, 1);
        assert_eq!(frames.frames[&1].chunks.get(&0), Some(&[0][..]));
        assert!(!frames.frames[&1].chunks.contains_key(&1));
        // The frame still completes with genuine chunks.
        let completed = frames.push_chunk(chunk(1), now).unwrap().unwrap();
        assert_eq!(completed.data, [0, 1]);
    }

    #[test]
    fn orphan_chunks_above_the_chunk_cap_are_not_stored() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        frames
            .push_chunk(
                FrameChunk {
                    frame_id: 7,
                    chunk_index: MAX_CHUNKS_PER_FRAME,
                    data: vec![1],
                },
                now,
            )
            .unwrap();
        frames
            .push_header(
                FrameHeader {
                    frame_id: 7,
                    total_chunks: 1,
                    total_size: 1,
                    ..header()
                },
                42,
                now,
            )
            .unwrap();
        // The rejected orphan index was never retained, so chunk 0 completes.
        let completed = frames
            .push_chunk(
                FrameChunk {
                    frame_id: 7,
                    chunk_index: 0,
                    data: vec![0],
                },
                now,
            )
            .unwrap()
            .unwrap();
        assert_eq!(completed.data, [0]);
    }

    #[test]
    fn loss_tracking_survives_u32_wrap() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        for frame_id in [u32::MAX - 1, u32::MAX, 0] {
            frames
                .push_header(
                    FrameHeader {
                        frame_id,
                        ..header()
                    },
                    42,
                    now,
                )
                .unwrap();
        }
        // Receiving 2 while 1 is missing must count the gap after the wrap.
        frames
            .push_header(
                FrameHeader {
                    frame_id: 2,
                    ..header()
                },
                42,
                now,
            )
            .unwrap();
        assert_eq!(frames.loss_ratio(now), 1.0 / 5.0);
    }

    #[test]
    fn keyframe_pruning_uses_serial_order_across_wrap() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        frames
            .push_header(
                FrameHeader {
                    frame_id: 0,
                    is_key_frame: false,
                    ..header()
                },
                42,
                now,
            )
            .unwrap();
        // A reordered pre-wrap keyframe must not delete the post-wrap assembly.
        frames
            .push_header(
                FrameHeader {
                    frame_id: u32::MAX - 1,
                    is_key_frame: true,
                    ..header()
                },
                42,
                now + Duration::from_millis(1),
            )
            .unwrap();
        assert!(frames.frames.contains_key(&0));
        // An older frame on the same side of the wrap is still pruned.
        frames
            .push_header(
                FrameHeader {
                    frame_id: 3,
                    is_key_frame: false,
                    ..header()
                },
                42,
                now + Duration::from_millis(2),
            )
            .unwrap();
        frames
            .push_header(
                FrameHeader {
                    frame_id: 4,
                    is_key_frame: true,
                    ..header()
                },
                42,
                now + Duration::from_millis(3),
            )
            .unwrap();
        assert!(!frames.frames.contains_key(&3));
        assert!(frames.frames.contains_key(&4));
    }

    #[test]
    fn receiver_timing_does_not_change_legacy_header_gap_loss() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        for frame_id in [1, 3, 2, 3] {
            frames
                .push_header(
                    FrameHeader {
                        frame_id,
                        ..header()
                    },
                    42,
                    now,
                )
                .unwrap();
        }
        // Legacy frame-header inference counts the gap immediately and duplicates
        // in its denominator. Packet telemetry must not silently retune ABR.
        assert_eq!(frames.loss_ratio(now), 1.0 / 5.0);
        assert_eq!(frames.loss_ratio(now + Duration::from_secs(5)), 1.0 / 5.0);
        assert_eq!(
            frames.loss_ratio(now + Duration::from_secs(5) + Duration::from_nanos(1)),
            0.0
        );
    }
}

#[cfg(test)]
mod transport_signal_tests {
    use super::*;

    fn header(frame_id: u32, total_chunks: u16) -> FrameHeader {
        FrameHeader {
            frame_id,
            width: 1,
            height: 1,
            is_key_frame: false,
            total_chunks,
            total_size: u32::from(total_chunks),
        }
    }

    fn chunk(frame_id: u32, chunk_index: u16) -> FrameChunk {
        FrameChunk {
            frame_id,
            chunk_index,
            data: vec![0],
        }
    }

    #[test]
    fn missing_chunks_count_after_reorder_grace_and_age_out() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        frames.push_header(header(1, 4), 0, now).unwrap();
        frames.push_chunk(chunk(1, 0), now).unwrap();
        // Inside the reorder grace a hole is not yet loss.
        assert_eq!(
            frames.chunk_loss_ratio(now + Duration::from_millis(50)),
            0.0
        );
        let after_grace = now + REORDER_GRACE;
        assert_eq!(frames.chunk_loss_ratio(after_grace), 3.0 / 4.0);
        assert_eq!(frames.congestion_loss_ratio(after_grace), 3.0 / 4.0);
        // Late fragments fill the hole: the provisional loss disappears.
        for index in 1..4 {
            frames.push_chunk(chunk(1, index), after_grace).unwrap();
        }
        assert_eq!(frames.chunk_loss_ratio(after_grace), 0.0);

        // An abandoned frame stays counted for 1 s, then ages out.
        frames.push_header(header(2, 4), 33, after_grace).unwrap();
        frames.push_chunk(chunk(2, 0), after_grace).unwrap();
        let expired = after_grace + ASSEMBLY_TIMEOUT + Duration::from_millis(1);
        frames.push_header(header(3, 4), 66, expired).unwrap();
        for index in 0..4 {
            frames.push_chunk(chunk(3, index), expired).unwrap();
        }
        assert_eq!(frames.chunk_loss_ratio(expired), 3.0 / 8.0);
        assert_eq!(
            frames.chunk_loss_ratio(expired + CONGESTION_WINDOW + Duration::from_millis(1)),
            0.0
        );
    }

    #[test]
    fn congestion_frame_loss_window_is_short() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        frames.push_header(header(1, 1), 0, now).unwrap();
        frames.push_chunk(chunk(1, 0), now).unwrap();
        frames.push_header(header(3, 1), 66, now).unwrap();
        frames.push_chunk(chunk(3, 0), now).unwrap();
        assert_eq!(frames.congestion_loss_ratio(now), 1.0 / 3.0);
        let later = now + Duration::from_millis(1500);
        frames.push_header(header(4, 1), 99, later).unwrap();
        assert_eq!(frames.congestion_loss_ratio(later), 0.0);
        // Telemetry loss keeps the 5 s window.
        assert!(frames.loss_ratio(later) > 0.0);
    }

    #[test]
    fn delay_gradient_uses_header_sender_timestamps() {
        let start = Instant::now();
        let feed = |extra_ms_per_frame: u64| {
            let mut frames = FrameAssembler::default();
            let mut last = start;
            for id in 0..10_u32 {
                // Sender stamps every 33 ms; the network adds a growing queue.
                let sent_ms = id * 33;
                let arrived = start
                    + Duration::from_millis(
                        u64::from(sent_ms) + u64::from(id) * extra_ms_per_frame,
                    );
                frames.push_header(header(id, 2), sent_ms, arrived).unwrap();
                // Fragment burst spacing must not affect the measurement.
                let burst = arrived + Duration::from_millis(u64::from(id) * 7);
                frames.push_chunk(chunk(id, 0), burst).unwrap();
                frames.push_chunk(chunk(id, 1), burst).unwrap();
                last = arrived;
            }
            (frames, last)
        };
        let (mut frames, last) = feed(0);
        assert!(frames.delay_gradient_ms_per_s(last).abs() < 1e-6);

        let (mut frames, last) = feed(3);
        let gradient = frames.delay_gradient_ms_per_s(last);
        // 3 ms extra per 36 ms of arrival time is ~83 ms/s of queue growth.
        assert!((gradient - 3000.0 / 36.0).abs() < 1.0, "{gradient}");
        frames.clear();
        assert_eq!(frames.delay_gradient_ms_per_s(last), 0.0);
    }

    #[test]
    fn video_is_idle_through_silence_and_refinements_until_the_wake_keyframe() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut frames = FrameAssembler::default();
        let push = |frames: &mut FrameAssembler, id: u32, key: bool, ms: u64| {
            let mut header = header(id, 1);
            header.is_key_frame = key;
            frames.push_header(header, ms as u32, at(ms)).unwrap();
            frames.push_chunk(chunk(id, 0), at(ms)).unwrap();
        };
        assert!(!frames.video_idle(start), "unknown before the first frame");
        push(&mut frames, 0, true, 0);
        for id in 1..10 {
            push(&mut frames, id, false, u64::from(id) * 16);
        }
        assert!(!frames.video_idle(at(144 + 249)));
        assert!(frames.video_idle(at(144 + 250)));
        // The host's two refinement frames, 150 ms apart.
        push(&mut frames, 10, false, 1_800);
        assert!(frames.video_idle(at(1_800)));
        push(&mut frames, 11, false, 1_950);
        assert!(frames.video_idle(at(1_950)));
        assert!(frames.video_idle(at(60_000)));
        push(&mut frames, 12, true, 60_000);
        assert!(!frames.video_idle(at(60_000)));
        // Hosts without wake keyframes: the third frame in a row ends it.
        for (id, idle) in [(13, true), (14, true), (15, false)] {
            push(&mut frames, id, false, 100_000 + u64::from(id));
            assert_eq!(frames.video_idle(at(100_000 + u64::from(id))), idle);
        }
    }

    #[test]
    fn delay_gradient_stays_continuous_across_sender_wrap_and_long_sessions() {
        let start = Instant::now();
        let mut frames = FrameAssembler::default();
        frames.record_delay(start, u32::MAX - 100);
        // Simulate an old absolute baseline which would cross the signed ring.
        frames.delay_base = Some((start, u32::MAX - 100));
        for index in 1..=6_u32 {
            frames.record_delay(
                start + Duration::from_millis(u64::from(index) * 50),
                (u32::MAX - 100).wrapping_add(index * 45),
            );
        }
        let slope = frames.delay_gradient_ms_per_s(start + Duration::from_millis(300));
        assert!((slope - 100.0).abs() < 0.001);
        assert_eq!(frames.delay_base.unwrap().1, 169);
    }

    #[test]
    fn delay_gradient_needs_enough_evidence() {
        let start = Instant::now();
        let mut frames = FrameAssembler::default();
        for id in 0..4_u32 {
            let arrived = start + Duration::from_millis(u64::from(id) * 100);
            frames
                .push_header(header(id, 1), id * 100, arrived)
                .unwrap();
        }
        let last = start + Duration::from_millis(300);
        assert_eq!(frames.delay_gradient_ms_per_s(last), 0.0);
    }

    #[test]
    fn flat_assembler_4k60_with_dropped_and_out_of_order_chunks() {
        let base = Instant::now();
        let mut frames = FrameAssembler::default();
        let stride = 1150usize;
        let total_chunks = 60u16;
        let tail = 420usize;
        let total_size = (usize::from(total_chunks) - 1) * stride + tail;
        let payload: Vec<u8> = (0..total_size)
            .map(|i| (i.wrapping_mul(31) ^ 0x5a) as u8)
            .collect();

        // Frame 1: arrives out-of-order via push_chunk_ref (zero-alloc flat path).
        let h1 = FrameHeader {
            frame_id: 1,
            width: 3840,
            height: 2160,
            is_key_frame: true,
            total_chunks,
            total_size: total_size as u32,
        };
        frames.push_header(h1.clone(), 0, base).unwrap();
        let mut assembled = None;
        for idx in (0..total_chunks).rev() {
            let start = usize::from(idx) * stride;
            let end = (start + stride).min(total_size);
            let res = frames
                .push_chunk_ref(
                    FrameChunkRef {
                        frame_id: 1,
                        chunk_index: idx,
                        data: &payload[start..end],
                    },
                    base + Duration::from_micros(u64::from(total_chunks - idx) * 50),
                )
                .unwrap();
            if res.is_some() {
                assembled = res;
            }
        }
        assert_eq!(assembled.unwrap().data, payload);

        // Frame 2: loses a chunk and expires cleanly at ASSEMBLY_TIMEOUT.
        let h2 = FrameHeader {
            frame_id: 2,
            is_key_frame: false,
            ..h1
        };
        let t2 = base + Duration::from_millis(16);
        frames.push_header(h2, 16, t2).unwrap();
        frames
            .push_chunk_ref(
                FrameChunkRef {
                    frame_id: 2,
                    chunk_index: 0,
                    data: &payload[..stride],
                },
                t2,
            )
            .unwrap();
        // Trigger exact timeout boundary on Frame 3 header.
        let t3 = t2 + ASSEMBLY_TIMEOUT;
        let h3 = FrameHeader {
            frame_id: 3,
            is_key_frame: false,
            ..h1
        };
        frames.push_header(h3, 1016, t3).unwrap();
        assert!(!frames.frames.contains_key(&2));
        assert!(frames.frames.contains_key(&3));
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_frame_assembler_4k60() {
        let base = Instant::now();
        let mut frames = FrameAssembler::default();
        let stride = 1150usize;
        let total_chunks = 60u16;
        let total_size = usize::from(total_chunks) * stride;
        let chunk_buf = vec![0xab_u8; stride];
        let start = Instant::now();
        let mut completed = 0u64;
        for frame_id in 0..1200u32 {
            let at = base + Duration::from_micros(u64::from(frame_id) * 16_667);
            frames
                .push_header(
                    FrameHeader {
                        frame_id,
                        width: 3840,
                        height: 2160,
                        is_key_frame: frame_id % 60 == 0,
                        total_chunks,
                        total_size: total_size as u32,
                    },
                    frame_id * 16,
                    at,
                )
                .unwrap();
            for chunk_index in 0..total_chunks {
                if frames
                    .push_chunk_ref(
                        FrameChunkRef {
                            frame_id,
                            chunk_index,
                            data: &chunk_buf,
                        },
                        at,
                    )
                    .unwrap()
                    .is_some()
                {
                    completed += 1;
                }
            }
        }
        let elapsed_us = start.elapsed().as_micros();
        println!(
            "10WH_BENCH frame_assembler_4k60 frames={completed} chunks={} total_us={elapsed_us}",
            completed * u64::from(total_chunks)
        );
    }
}
