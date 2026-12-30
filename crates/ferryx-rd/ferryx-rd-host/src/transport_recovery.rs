//! Deadline-bound recent-frame cache. Each retry is sealed with a fresh nonce.
use ferryx_rd_proto::FrameNack;
use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

const DEADLINE: Duration = Duration::from_millis(100);
const MAX_DEADLINE: Duration = Duration::from_millis(500);
const RETENTION: Duration = Duration::from_millis(200);
const MAX_RETENTION: Duration = Duration::from_millis(600);
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_FRAMES: usize = 48;
const MAX_RETRIES: u8 = 2;

/// RTT-adaptive retransmission deadline: stays at 100 ms on LAN (RTT <= 40 ms)
/// and scales up to 500 ms on WAN links (100–300 ms RTT) so NACKs can complete
/// within one round-trip instead of collapsing to 0%.
fn adaptive_deadline(rtt: Duration) -> Duration {
    DEADLINE
        .max(
            rtt.saturating_mul(2)
                .saturating_add(Duration::from_millis(20)),
        )
        .min(MAX_DEADLINE)
}

fn adaptive_retention(rtt: Duration) -> Duration {
    RETENTION
        .max(adaptive_deadline(rtt).saturating_add(Duration::from_millis(100)))
        .min(MAX_RETENTION)
}

enum FrameStore {
    /// Zero-copy frame payload retained directly from the encoded video buffer.
    Contiguous {
        data: Arc<Vec<u8>>,
        chunk_size: usize,
        total_chunks: u16,
        /// Lazily allocated on first NACK for this frame (zero allocs on clean links).
        retries: Vec<u8>,
    },
    /// Sparse chunk storage for legacy per-chunk `begin` + `retain` callers/tests.
    #[cfg(test)]
    Sparse { chunks: Vec<Option<(Vec<u8>, u8)>> },
}

impl FrameStore {
    fn can_retry(&self, index: u16) -> bool {
        match self {
            Self::Contiguous {
                total_chunks,
                retries,
                ..
            } => {
                index < *total_chunks
                    && retries.get(usize::from(index)).copied().unwrap_or(0) < MAX_RETRIES
            }
            #[cfg(test)]
            Self::Sparse { chunks } => chunks
                .get(usize::from(index))
                .and_then(|entry| entry.as_ref())
                .is_some_and(|(_, retries)| *retries < MAX_RETRIES),
        }
    }

    fn take_retransmit_into(&mut self, frame_id: u32, index: u16, out: &mut Vec<u8>) -> bool {
        match self {
            Self::Contiguous {
                data,
                chunk_size,
                total_chunks,
                retries,
            } => {
                if index >= *total_chunks {
                    return false;
                }
                let idx = usize::from(index);
                if retries.is_empty() {
                    retries.resize(usize::from(*total_chunks), 0);
                }
                if retries[idx] >= MAX_RETRIES {
                    return false;
                }
                let start = idx.saturating_mul(*chunk_size);
                if start >= data.len() {
                    return false;
                }
                let end = start.saturating_add(*chunk_size).min(data.len());
                retries[idx] += 1;
                out.clear();
                out.reserve(6 + (end - start));
                out.extend_from_slice(&frame_id.to_le_bytes());
                out.extend_from_slice(&index.to_le_bytes());
                out.extend_from_slice(&data[start..end]);
                true
            }
            #[cfg(test)]
            Self::Sparse { chunks } => {
                let Some(Some((payload, retries))) = chunks.get_mut(usize::from(index)) else {
                    return false;
                };
                if *retries >= MAX_RETRIES {
                    return false;
                }
                *retries += 1;
                out.clear();
                out.extend_from_slice(payload);
                true
            }
        }
    }
}

struct CachedFrame {
    id: u32,
    encoded: Instant,
    bytes: usize,
    store: FrameStore,
}

#[derive(Default)]
pub(super) struct Recovery {
    pub enabled: bool,
    loss_permille: u16,
    last_rtt: Duration,
    bytes: usize,
    frames: VecDeque<CachedFrame>,
    pending: VecDeque<(u32, u16, Duration)>,
    pending_set: HashSet<(u32, u16)>,
}

impl Recovery {
    pub fn redundancy(&self) -> f64 {
        (f64::from(self.loss_permille) / 1000.0 * 2.0).clamp(0.0, 0.2)
    }

    fn prune(&mut self, now: Instant) {
        let retention = adaptive_retention(self.last_rtt);
        while self
            .frames
            .front()
            .is_some_and(|f| now.saturating_duration_since(f.encoded) >= retention)
        {
            self.bytes -= self.frames.pop_front().unwrap().bytes;
        }
    }

    /// Retains an entire encoded frame buffer zero-copy via `Arc<Vec<u8>>`.
    /// Eliminates per-chunk `to_vec()` allocations and `BTreeMap` insertions on
    /// the host video send hot path while preserving `MAX_BYTES` and `MAX_FRAMES`.
    pub fn retain_frame(
        &mut self,
        frame: u32,
        encoded: Instant,
        data: Arc<Vec<u8>>,
        chunk_size: usize,
    ) {
        self.prune(encoded);
        if !self.enabled || data.is_empty() || chunk_size == 0 || data.len() > MAX_BYTES {
            return;
        }
        let Ok(total_chunks) = u16::try_from(data.len().div_ceil(chunk_size)) else {
            return;
        };
        // A wrapped frame ID must never alias old payloads.
        if let Some(index) = self.frames.iter().position(|f| f.id == frame) {
            self.bytes -= self.frames.remove(index).unwrap().bytes;
        }
        while self.frames.len() >= MAX_FRAMES {
            self.bytes -= self.frames.pop_front().unwrap().bytes;
        }
        while self.bytes + data.len() > MAX_BYTES && !self.frames.is_empty() {
            self.bytes -= self.frames.pop_front().unwrap().bytes;
        }
        let bytes = data.len();
        self.bytes += bytes;
        self.frames.push_back(CachedFrame {
            id: frame,
            encoded,
            bytes,
            store: FrameStore::Contiguous {
                data,
                chunk_size,
                total_chunks,
                retries: Vec::new(),
            },
        });
    }

    #[cfg(test)]
    pub fn begin(&mut self, frame: u32, encoded: Instant) {
        self.prune(encoded);
        if !self.enabled {
            return;
        }
        // A wrapped frame ID must never alias old payloads.
        if let Some(index) = self.frames.iter().position(|f| f.id == frame) {
            self.bytes -= self.frames.remove(index).unwrap().bytes;
        }
        while self.frames.len() >= MAX_FRAMES {
            self.bytes -= self.frames.pop_front().unwrap().bytes;
        }
        self.frames.push_back(CachedFrame {
            id: frame,
            encoded,
            bytes: 0,
            store: FrameStore::Sparse { chunks: Vec::new() },
        });
    }

    #[cfg(test)]
    pub fn retain(&mut self, index: u16, payload: &[u8]) {
        if !self.enabled || payload.len() > MAX_BYTES {
            return;
        }
        while self.bytes + payload.len() > MAX_BYTES && self.frames.len() > 1 {
            self.bytes -= self.frames.pop_front().unwrap().bytes;
        }
        if self.bytes + payload.len() > MAX_BYTES {
            return;
        }
        if let Some(frame) = self.frames.back_mut() {
            if let FrameStore::Sparse { chunks } = &mut frame.store {
                let idx = usize::from(index);
                if chunks.len() <= idx {
                    chunks.resize_with(idx + 1, || None);
                }
                if chunks[idx].is_none() {
                    chunks[idx] = Some((payload.to_vec(), 0));
                    frame.bytes += payload.len();
                    self.bytes += payload.len();
                }
            }
        }
    }

    /// Queue only; the sender drains this through its paced burst dispatch.
    pub fn enqueue(&mut self, nack: FrameNack, now: Instant) {
        if !self.enabled {
            return;
        }
        self.loss_permille = nack.loss_permille;
        let rtt = Duration::from_millis(u64::from(nack.rtt_ms));
        if nack.rtt_ms != u16::MAX {
            self.last_rtt = rtt;
        }
        self.prune(now);
        let Some(frame) = self.frames.iter().rev().find(|f| f.id == nack.frame_id) else {
            return;
        };
        let deadline = adaptive_deadline(rtt);
        if nack.rtt_ms == u16::MAX
            || now
                .saturating_duration_since(frame.encoded)
                .saturating_add(rtt)
                >= deadline
        {
            return;
        }
        for index in nack.missing {
            if self.pending.len() >= ferryx_rd_proto::MAX_NACK_INDICES {
                break;
            }
            let key = (nack.frame_id, index);
            if frame.store.can_retry(index) && self.pending_set.insert(key) {
                self.pending.push_back((key.0, key.1, rtt));
            }
        }
    }

    /// Recheck the deadline at dispatch, not merely when a NACK is received.
    /// Writes the encoded `FrameChunk` wire payload into `out` to avoid per-retry allocation.
    pub fn next_into(&mut self, now: Instant, out: &mut Vec<u8>) -> bool {
        self.prune(now);
        while let Some((id, index, rtt)) = self.pending.pop_front() {
            self.pending_set.remove(&(id, index));
            let Some(frame) = self.frames.iter_mut().rev().find(|f| f.id == id) else {
                continue;
            };
            let deadline = adaptive_deadline(rtt);
            if now
                .saturating_duration_since(frame.encoded)
                .saturating_add(rtt)
                >= deadline
            {
                continue;
            }
            if frame.store.take_retransmit_into(id, index, out) {
                return true;
            }
        }
        false
    }

    #[cfg(test)]
    pub fn next(&mut self, now: Instant) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        self.next_into(now, &mut out).then_some(out)
    }

    #[cfg(test)]
    pub fn request(&mut self, nack: FrameNack, now: Instant) -> Vec<Vec<u8>> {
        self.enqueue(nack, now);
        std::iter::from_fn(|| self.next(now)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nack(id: u32) -> FrameNack {
        FrameNack {
            frame_id: id,
            loss_permille: 80,
            rtt_ms: 10,
            missing: vec![0, 0, 0, 1],
        }
    }

    #[test]
    fn receiver_rtt_bounds_admission_and_each_dispatch() {
        let now = Instant::now();
        let mut ring = Recovery {
            enabled: true,
            ..Default::default()
        };
        ring.begin(1, now);
        ring.retain(0, &[1]);
        let mut feedback = nack(1);
        feedback.rtt_ms = u16::MAX;
        ring.enqueue(feedback.clone(), now);
        assert!(ring.next(now).is_none());

        // Low RTT (30 ms): adaptive deadline stays at 100 ms.
        feedback.rtt_ms = 30;
        ring.enqueue(feedback.clone(), now + Duration::from_millis(70));
        assert!(ring.next(now + Duration::from_millis(70)).is_none());
        ring.enqueue(feedback.clone(), now + Duration::from_millis(69));
        assert!(ring.next(now + Duration::from_millis(70)).is_none());
        ring.enqueue(feedback.clone(), now + Duration::from_millis(69));
        assert_eq!(ring.next(now + Duration::from_millis(69)), Some(vec![1]));

        // High WAN RTT (150 ms): adaptive deadline expands to 320 ms so NACK succeeds.
        ring.begin(2, now);
        ring.retain(0, &[2]);
        feedback.frame_id = 2;
        feedback.rtt_ms = 150;
        ring.enqueue(feedback.clone(), now + Duration::from_millis(20));
        assert_eq!(ring.next(now + Duration::from_millis(20)), Some(vec![2]));
        // Past 320 ms adaptive deadline (age 170 + rtt 150 >= 320): rejected.
        ring.enqueue(feedback.clone(), now + Duration::from_millis(170));
        assert!(ring.next(now + Duration::from_millis(170)).is_none());

        // Extreme RTT capped at MAX_DEADLINE (500 ms).
        ring.begin(3, now);
        ring.retain(0, &[3]);
        feedback.frame_id = 3;
        feedback.rtt_ms = 480;
        ring.enqueue(feedback.clone(), now + Duration::from_millis(20));
        assert!(ring.next(now + Duration::from_millis(20)).is_none());
        feedback.rtt_ms = 479;
        ring.enqueue(feedback, now + Duration::from_millis(20));
        assert_eq!(ring.next(now + Duration::from_millis(20)), Some(vec![3]));
    }

    #[test]
    fn recent_frames_survive_new_frame_and_deduplicate_requests() {
        let now = Instant::now();
        let mut ring = Recovery {
            enabled: true,
            ..Default::default()
        };
        ring.begin(u32::MAX, now);
        ring.retain(0, &[1, 2, 3]);
        ring.begin(0, now + Duration::from_millis(16));
        ring.retain(0, &[4]);
        assert_eq!(
            ring.request(nack(u32::MAX), now + Duration::from_millis(20)),
            [vec![1, 2, 3]]
        );
        assert_eq!(
            ring.request(nack(u32::MAX), now + Duration::from_millis(25)),
            [vec![1, 2, 3]]
        );
        assert!(ring
            .request(nack(u32::MAX), now + Duration::from_millis(26))
            .is_empty());
        assert_eq!(ring.redundancy(), 0.16);
    }

    #[test]
    fn queued_retry_expires_at_exact_encode_deadline() {
        let now = Instant::now();
        let mut ring = Recovery {
            enabled: true,
            ..Default::default()
        };
        ring.begin(1, now);
        ring.retain(0, &[1]);
        ring.enqueue(nack(1), now + DEADLINE - Duration::from_nanos(1));
        assert!(ring.next(now + DEADLINE).is_none());
        ring.prune(now + RETENTION);
        assert_eq!(ring.bytes, 0);
        assert!(ring.frames.is_empty());
    }

    #[test]
    fn memory_frame_and_queue_bounds_hold() {
        let now = Instant::now();
        let mut ring = Recovery {
            enabled: true,
            ..Default::default()
        };
        ring.begin(1, now);
        ring.retain(0, &vec![0; MAX_BYTES]);
        ring.retain(1, &[1]);
        assert_eq!(ring.bytes, MAX_BYTES);
        ring.begin(2, now);
        ring.retain(0, &[2]);
        assert_eq!(ring.bytes, 1);
        for id in 3..100 {
            ring.begin(id, now);
        }
        assert_eq!(ring.frames.len(), MAX_FRAMES);
        assert!(ring.frames.iter().all(|f| f.id != 1));
    }

    #[test]
    fn disabled_peer_has_no_cache_or_redundancy_effect() {
        let now = Instant::now();
        let mut ring = Recovery::default();
        ring.begin(1, now);
        ring.retain(0, &[1]);
        assert!(ring.request(nack(1), now).is_empty());
        assert!(ring.frames.is_empty());
        assert_eq!(ring.bytes, 0);
        assert_eq!(ring.redundancy(), 0.0);
    }

    #[test]
    fn zero_copy_retain_frame_retransmits_exact_chunks_under_wan_rtt() {
        let now = Instant::now();
        let mut ring = Recovery {
            enabled: true,
            ..Default::default()
        };
        let frame_bytes: Vec<u8> = (0..3000).map(|i| (i * 17 + 3) as u8).collect();
        ring.retain_frame(42, now, Arc::new(frame_bytes.clone()), 1150);
        let nack = FrameNack {
            frame_id: 42,
            loss_permille: 30,
            rtt_ms: 250,
            missing: vec![0, 2, 2, 0, 99],
        };
        // At 250 ms RTT, adaptive deadline is 500 ms and retention is 600 ms.
        let at = now + Duration::from_millis(200);
        let resent = ring.request(nack, at);
        assert_eq!(resent.len(), 2);
        // Chunk 0: 6-byte FrameChunk header + bytes[0..1150]
        assert_eq!(&resent[0][..4], &42u32.to_le_bytes());
        assert_eq!(&resent[0][4..6], &0u16.to_le_bytes());
        assert_eq!(&resent[0][6..], &frame_bytes[0..1150]);
        // Chunk 2 (short tail): 6-byte FrameChunk header + bytes[2300..3000]
        assert_eq!(&resent[1][..4], &42u32.to_le_bytes());
        assert_eq!(&resent[1][4..6], &2u16.to_le_bytes());
        assert_eq!(&resent[1][6..], &frame_bytes[2300..3000]);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_host_recovery_retain_and_enqueue() {
        let now = Instant::now();
        let mut ring = Recovery {
            enabled: true,
            ..Default::default()
        };
        let frame_data = Arc::new(vec![0x5au8; 60 * 1150]);
        let start = Instant::now();
        for id in 0..3600u32 {
            ring.retain_frame(id, now, Arc::clone(&frame_data), 1150);
        }
        let retain_us = start.elapsed().as_micros();

        let missing: Vec<u16> = (0..128).collect();
        let start_enq = Instant::now();
        let mut total_enqueued = 0usize;
        for _ in 0..10_000 {
            ring.enqueue(
                FrameNack {
                    frame_id: 3599,
                    loss_permille: 50,
                    rtt_ms: 150,
                    missing: missing.clone(),
                },
                now + Duration::from_millis(20),
            );
            total_enqueued += ring.pending.len();
            ring.pending.clear();
            ring.pending_set.clear();
        }
        let enqueue_us = start_enq.elapsed().as_micros();
        println!(
            "10WH_BENCH host_recovery retain_3600f_us={retain_us} enqueue_10k_128m_us={enqueue_us} total={total_enqueued}"
        );
    }
}
