//! Negotiated video repair and bounded per-frame NACK scheduling.
use super::*;
use ferryx_rd_proto::{FrameNack, FrameParity, MAX_NACK_INDICES};

const NACK_GRACE: Duration = Duration::from_millis(4);
const NACK_INTERVAL: Duration = Duration::from_millis(12);
const RECOVERY_DEADLINE: Duration = Duration::from_millis(100);
const MAX_RECOVERY_DEADLINE: Duration = Duration::from_millis(500);
const MAX_PARITY_BYTES: usize = 2 * 1024 * 1024;
const MAX_NACKS: u8 = 3;

/// RTT-adaptive recovery deadline: stays at 100 ms on LAN (RTT <= 40 ms) and
/// scales up to 500 ms on WAN links (100–300 ms RTT) so NACKs do not collapse
/// to 0% whenever `RTT >= 95 ms`.
fn adaptive_deadline(rtt: Duration) -> Duration {
    RECOVERY_DEADLINE
        .max(
            rtt.saturating_mul(2)
                .saturating_add(Duration::from_millis(20)),
        )
        .min(MAX_RECOVERY_DEADLINE)
}

impl FrameAssembler {
    pub fn push_parity(
        &mut self,
        parity: FrameParity,
        now: Instant,
    ) -> Result<Option<AssembledFrame>, MediaAssemblyError> {
        self.completed_started_at = None;
        self.maybe_expire(now);
        let frame_id = parity.frame_id;
        let Some(frame) = self.frames.get_mut(&frame_id) else {
            return Ok(None);
        };
        if parity.parity_count == 0
            || parity.parity_count > frame.header.total_chunks
            || parity.parity_index >= parity.parity_count
            || parity.data.len() > ferryx_rd_proto::MAX_VIDEO_CHUNK_BYTES
            || frame
                .parity_count
                .is_some_and(|count| count != parity.parity_count)
        {
            return Err(MediaAssemblyError::InvalidChunkIndex);
        }
        let stripe = parity.parity_index;
        let retained: usize = frame.parity.values().map(|p| p.data.len()).sum();
        if !frame.parity.contains_key(&parity.parity_index)
            && retained + parity.data.len() <= MAX_PARITY_BYTES
        {
            frame.parity_count = Some(parity.parity_count);
            frame.parity.insert(parity.parity_index, parity);
        }
        self.repair(frame_id, Some(stripe));
        self.finish_if_complete(frame_id, now)
    }

    /// Repairs one stripe, or every retained stripe when `stripe` is `None`.
    /// Stripes are disjoint, so a new chunk or parity can only change its own
    /// stripe; checking just that one gives the same result as a full scan.
    pub(super) fn repair(&mut self, frame_id: u32, stripe: Option<u16>) {
        let Some(frame) = self.frames.get_mut(&frame_id) else {
            return;
        };
        match stripe {
            Some(stripe) => Self::repair_stripe(frame, stripe),
            None => {
                let stripes: Vec<u16> = frame.parity.keys().copied().collect();
                for stripe in stripes {
                    Self::repair_stripe(frame, stripe);
                }
            }
        }
    }

    fn repair_stripe(frame: &mut FrameAssembly, stripe: u16) {
        let total = frame.header.total_chunks;
        let Some(parity) = frame.parity.get(&stripe) else {
            return;
        };
        let step = usize::from(parity.parity_count);
        if let Some((index, bytes)) =
            ferryx_rd_proto::recover_chunk(parity, total, |i| frame.chunks.get(&i))
        {
            if frame.payload_bytes + bytes.len() <= frame.header.total_size as usize
                && frame.chunks.insert_slice(index, &bytes, &frame.header)
            {
                frame.payload_bytes += bytes.len();
                frame.recovered += 1;
            }
        }
        // A complete stripe can never use its parity again.
        if (stripe..total)
            .step_by(step)
            .all(|index| frame.chunks.contains_key(&index))
        {
            frame.parity.remove(&stripe);
        }
    }

    /// Prioritize the earliest eligible incomplete dependency, not the newest
    /// header: continuously arriving frames must not starve reference repair.
    /// Reordering gets 4 ms, with at most three requests 12 ms apart; measured
    /// RTT must fit the remaining adaptive assembly budget.
    pub fn recovery_nack(&mut self, now: Instant, loss_ratio: f64) -> Option<FrameNack> {
        self.recovery_nack_with_rtt(now, loss_ratio, Duration::ZERO)
    }

    pub fn recovery_nack_with_rtt(
        &mut self,
        now: Instant,
        loss_ratio: f64,
        rtt: Duration,
    ) -> Option<FrameNack> {
        let deadline = adaptive_deadline(rtt);
        let newest = self.expected_frame_id?.wrapping_sub(1);
        let id = self
            .frames
            .iter()
            .filter(|(_, frame)| {
                let age = now.saturating_duration_since(frame.started);
                age >= NACK_GRACE
                    && age.saturating_add(rtt) < deadline
                    && frame.nack_count < MAX_NACKS
                    && frame.nack_at.map_or(true, |last| {
                        now.saturating_duration_since(last) >= NACK_INTERVAL
                    })
                    && !Self::complete(frame)
            })
            .max_by_key(|(id, _)| newest.wrapping_sub(**id))
            .map(|(id, _)| *id)?;
        let frame = self.frames.get_mut(&id)?;
        let age = now.saturating_duration_since(frame.started);
        if age.saturating_add(rtt) >= deadline
            || !(NACK_GRACE..deadline).contains(&age)
            || frame.nack_count >= MAX_NACKS
            || frame
                .nack_at
                .is_some_and(|last| now.saturating_duration_since(last) < NACK_INTERVAL)
        {
            return None;
        }
        let missing: Vec<_> = (0..frame.header.total_chunks)
            .filter(|index| !frame.chunks.contains_key(index))
            .take(MAX_NACK_INDICES)
            .collect();
        if missing.is_empty() {
            return None;
        }
        frame.nack_at = Some(now);
        frame.nack_count += 1;
        Some(FrameNack {
            frame_id: id,
            loss_permille: (loss_ratio.clamp(0.0, 1.0) * 1000.0).round() as u16,
            rtt_ms: rtt.as_micros().div_ceil(1000).min(u128::from(u16::MAX)) as u16,
            missing,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(id: u32, count: u16) -> FrameHeader {
        FrameHeader {
            frame_id: id,
            width: 2,
            height: 2,
            is_key_frame: false,
            screen_idle: false,
            total_chunks: count,
            total_size: u32::from(count) * 3 - 2,
        }
    }

    #[test]
    fn repair_before_or_after_remaining_chunks_is_byte_exact() {
        let now = Instant::now();
        let data = [vec![1, 2, 3], vec![4, 5, 6], vec![7]];
        for missing in 0..3 {
            for parity_first in [false, true] {
                let mut frames = FrameAssembler::default();
                frames.push_header(header(1, 3), 55, now).unwrap();
                let parity = ferryx_rd_proto::build_parity(1, &data, 1).remove(0);
                if parity_first {
                    assert!(frames.push_parity(parity.clone(), now).unwrap().is_none());
                }
                let mut result = None;
                for (index, bytes) in data.iter().enumerate() {
                    if index != missing {
                        result = frames
                            .push_chunk(
                                FrameChunk {
                                    frame_id: 1,
                                    chunk_index: index as u16,
                                    data: bytes.clone(),
                                },
                                now,
                            )
                            .unwrap()
                            .or(result);
                    }
                }
                if !parity_first {
                    result = frames.push_parity(parity, now).unwrap();
                }
                let frame = result.unwrap();
                assert_eq!(frame.data, [1, 2, 3, 4, 5, 6, 7]);
                assert_eq!(frame.timestamp_ms, 55);
                // Recovered loss must remain visible to ABR rather than
                // making parity mask congestion and induce an upward probe.
                assert_eq!(frames.chunk_loss_ratio(now), 1.0 / 3.0);
            }
        }
    }

    #[test]
    fn nack_grace_retry_budget_deadline_and_latest_frame_are_exact() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        frames.push_header(header(u32::MAX, 3), 0, now).unwrap();
        frames
            .push_chunk(
                FrameChunk {
                    frame_id: u32::MAX,
                    chunk_index: 0,
                    data: vec![1, 2, 3],
                },
                now,
            )
            .unwrap();
        assert!(frames
            .recovery_nack(now + NACK_GRACE - Duration::from_nanos(1), 0.125)
            .is_none());
        let nack = frames.recovery_nack(now + NACK_GRACE, 0.125).unwrap();
        assert_eq!(nack.missing, [1, 2]);
        assert_eq!(nack.loss_permille, 125);
        assert!(frames.recovery_nack(now + NACK_GRACE, 0.0).is_none());
        assert!(frames
            .recovery_nack(now + NACK_GRACE + NACK_INTERVAL, 0.0)
            .is_some());
        assert!(frames
            .recovery_nack(now + NACK_GRACE + NACK_INTERVAL * 2, 0.0)
            .is_some());
        assert!(frames
            .recovery_nack(now + NACK_GRACE + NACK_INTERVAL * 3, 0.0)
            .is_none());
        frames.push_header(header(0, 3), 0, now).unwrap();
        assert_eq!(
            frames
                .recovery_nack(now + NACK_GRACE, 0.0)
                .unwrap()
                .frame_id,
            0
        );
        assert!(frames.recovery_nack(now + RECOVERY_DEADLINE, 0.0).is_none());
    }

    #[test]
    fn nack_requires_rtt_to_fit_remaining_frame_deadline() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        frames.push_header(header(1, 3), 0, now).unwrap();
        // Low LAN RTT (30 ms): deadline stays at 100 ms.
        assert!(frames
            .recovery_nack_with_rtt(
                now + Duration::from_millis(70),
                0.1,
                Duration::from_millis(30)
            )
            .is_none());
        let lan_nack = frames
            .recovery_nack_with_rtt(
                now + Duration::from_millis(69),
                0.1,
                Duration::from_micros(29_001),
            )
            .unwrap();
        assert_eq!(lan_nack.rtt_ms, 30);

        // High WAN RTT (150 ms): deadline scales to 320 ms so NACK is not disabled.
        let mut wan = FrameAssembler::default();
        wan.push_header(header(2, 4), 0, now).unwrap();
        let wan_nack = wan
            .recovery_nack_with_rtt(
                now + Duration::from_millis(20),
                0.03,
                Duration::from_millis(150),
            )
            .unwrap();
        assert_eq!(wan_nack.frame_id, 2);
        assert_eq!(wan_nack.rtt_ms, 150);
        // Past 320 ms adaptive deadline (age 170 + rtt 150 >= 320): rejected.
        assert!(wan
            .recovery_nack_with_rtt(
                now + Duration::from_millis(170),
                0.03,
                Duration::from_millis(150),
            )
            .is_none());

        // Extreme RTT (480 ms) hits MAX_RECOVERY_DEADLINE (500 ms) cap.
        let mut extreme = FrameAssembler::default();
        extreme.push_header(header(3, 4), 0, now).unwrap();
        let at = now + Duration::from_millis(20);
        assert!(extreme
            .recovery_nack_with_rtt(at, 0.1, Duration::from_millis(480))
            .is_none());
        assert!(extreme
            .recovery_nack_with_rtt(at, 0.1, Duration::from_millis(481))
            .is_none());
        let edge = extreme
            .recovery_nack_with_rtt(at, 0.1, Duration::from_micros(478_001))
            .unwrap();
        assert_eq!(edge.rtt_ms, 479);
    }

    #[test]
    fn continuous_headers_do_not_starve_earlier_dependencies() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        frames.push_header(header(u32::MAX, 3), 0, now).unwrap();
        frames
            .push_header(header(0, 3), 0, now + Duration::from_millis(16))
            .unwrap();
        let at = now + Duration::from_millis(20);
        let rtt = Duration::from_millis(10);
        assert_eq!(
            frames
                .recovery_nack_with_rtt(at, 0.1, rtt)
                .unwrap()
                .frame_id,
            u32::MAX
        );
        // While the earlier request waits for its retry interval, repair the
        // next dependency rather than blocking all recovery behind one frame.
        assert_eq!(
            frames
                .recovery_nack_with_rtt(at, 0.1, rtt)
                .unwrap()
                .frame_id,
            0
        );
        frames
            .push_header(header(1, 3), 0, now + Duration::from_millis(32))
            .unwrap();
        assert_eq!(
            frames
                .recovery_nack_with_rtt(now + Duration::from_millis(36), 0.1, rtt)
                .unwrap()
                .frame_id,
            u32::MAX
        );
        // Earlier frames cannot consume a budget they can no longer meet.
        assert_eq!(
            frames
                .recovery_nack_with_rtt(now + Duration::from_millis(90), 0.1, rtt)
                .unwrap()
                .frame_id,
            0
        );
    }

    #[test]
    fn late_retransmit_repairs_only_its_stripe_and_drops_spent_parity() {
        let now = Instant::now();
        let data = [vec![1, 2, 3], vec![4, 5, 6], vec![7, 8, 9], vec![10]];
        let mut frames = FrameAssembler::default();
        frames.push_header(header(1, 4), 9, now).unwrap();
        let chunk = |index: usize| FrameChunk {
            frame_id: 1,
            chunk_index: index as u16,
            data: data[index].clone(),
        };
        // Stripe 0 = {0, 2} loses both; stripe 1 = {1, 3} loses chunk 1.
        assert!(frames.push_chunk(chunk(3), now).unwrap().is_none());
        for parity in ferryx_rd_proto::build_parity(1, &data, 2) {
            assert!(frames.push_parity(parity, now).unwrap().is_none());
        }
        assert_eq!(frames.frames[&1].chunks.get(&1), Some(data[1].as_slice()));
        assert_eq!(frames.frames[&1].recovered, 1);
        assert_eq!(
            frames.frames[&1].parity.keys().copied().collect::<Vec<_>>(),
            [0]
        );
        // A mismatched stripe count is still rejected after stripe 1's
        // parity was dropped.
        let wrong = ferryx_rd_proto::build_parity(1, &data, 1).remove(0);
        assert!(frames.push_parity(wrong, now).is_err());
        // The NACK retransmit of chunk 2 leaves stripe 0 with one hole.
        let frame = frames.push_chunk(chunk(2), now).unwrap().unwrap();
        assert_eq!(frame.data, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        assert_eq!(frames.chunk_loss_ratio(now), 2.0 / 4.0);
    }

    #[test]
    fn invalid_and_orphan_parity_cannot_allocate_or_repair() {
        let now = Instant::now();
        let mut frames = FrameAssembler::default();
        let mut parity = ferryx_rd_proto::build_parity(1, &[vec![1]], 1).remove(0);
        assert!(frames.push_parity(parity.clone(), now).unwrap().is_none());
        assert!(frames.frames.is_empty());
        frames.push_header(header(1, 3), 0, now).unwrap();
        parity.parity_count = 4;
        assert!(frames.push_parity(parity, now).is_err());
        assert!(frames.frames[&1].parity.is_empty());
    }

    #[test]
    fn wan_high_rtt_and_small_frame_fec_recover_loss_without_collapse() {
        let now = Instant::now();
        let rtt = Duration::from_millis(250);
        let redundancy = 0.04; // 2% loss -> 4% target redundancy
        let data = [
            vec![10, 11, 12],
            vec![20, 21, 22],
            vec![30, 31, 32],
            vec![40],
        ];
        // Small 4-chunk P-frame gets 1 parity chunk under 2% loss instead of 0.
        let parity_count = ferryx_rd_proto::parity_count_for(data.len(), redundancy);
        assert_eq!(parity_count, 1);

        // Single-packet loss recovered immediately via FEC.
        let mut fec_frames = FrameAssembler::default();
        fec_frames.push_header(header(10, 4), 100, now).unwrap();
        for (i, bytes) in data.iter().enumerate() {
            if i != 1 {
                fec_frames
                    .push_chunk(
                        FrameChunk {
                            frame_id: 10,
                            chunk_index: i as u16,
                            data: bytes.clone(),
                        },
                        now,
                    )
                    .unwrap();
            }
        }
        let parity = ferryx_rd_proto::build_parity(10, &data, parity_count).remove(0);
        let repaired = fec_frames.push_parity(parity, now).unwrap().unwrap();
        assert_eq!(repaired.data, [10, 11, 12, 20, 21, 22, 30, 31, 32, 40]);

        // Two-packet loss at 250 ms WAN RTT still emits a NACK instead of collapsing.
        let mut nack_frames = FrameAssembler::default();
        nack_frames.push_header(header(11, 4), 116, now).unwrap();
        nack_frames
            .push_chunk(
                FrameChunk {
                    frame_id: 11,
                    chunk_index: 0,
                    data: data[0].clone(),
                },
                now,
            )
            .unwrap();
        let nack = nack_frames
            .recovery_nack_with_rtt(now + Duration::from_millis(10), 0.03, rtt)
            .expect("NACK must remain active at 250 ms WAN RTT");
        assert_eq!(nack.frame_id, 11);
        assert_eq!(nack.rtt_ms, 250);
        assert_eq!(nack.missing, [1, 2, 3]);
    }
}
