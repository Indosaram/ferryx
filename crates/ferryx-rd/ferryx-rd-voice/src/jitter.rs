//! Playout-delay target from recent arrival jitter.
use std::collections::VecDeque;

use crate::FRAME_US;

/// Arrivals older than this (relative to the newest) no longer count.
const WINDOW_US: u64 = 2_000_000;
/// Bounds the window when a sender floods far past 100 frames/s.
const MAX_SAMPLES: usize = 512;
const MIN_TARGET_US: u64 = 10_000;
const MAX_TARGET_US: u64 = 60_000;
/// Arrivals, counted rather than timed so that a pause does not empty the
/// history, that must all be on time before a link counts as clean: 20 s of
/// speech, so that a hiccup every few seconds keeps the margin.
const CLEAN_HISTORY: usize = 2_000;
/// Spread of transit times a clean link (a LAN) stays within.
const CLEAN_SPREAD_US: i64 = 2_000;

/// target = clamp(p95 jitter over the last 2 s + 10 ms, 10 ms, 60 ms), where a
/// packet's jitter is its transit time minus the fastest transit in the window
/// and transit = arrival - frame_index * 10 ms. Using the frame index rather
/// than `capture_us` measures delay against the playout timeline itself, and
/// stays exact across DTX pauses because `frame_seq` keeps counting.
pub(crate) struct JitterEstimator {
    /// (arrival_us, transit_us)
    samples: VecDeque<(u64, i64)>,
    scratch: Vec<i64>,
    /// Transit of the last [`CLEAN_HISTORY`] arrivals.
    history: VecDeque<i64>,
    target_us: u64,
}

impl JitterEstimator {
    pub(crate) fn new() -> Self {
        Self {
            samples: VecDeque::new(),
            scratch: Vec::new(),
            history: VecDeque::with_capacity(CLEAN_HISTORY + 1),
            target_us: MIN_TARGET_US,
        }
    }

    /// Forgets every arrival: the sender restarted its `frame_seq` timeline.
    pub(crate) fn clear(&mut self) {
        self.samples.clear();
        self.history.clear();
        self.target_us = MIN_TARGET_US;
    }

    /// `frame_index` is the sender's `frame_seq` unwrapped to a continuous count.
    pub(crate) fn record(&mut self, arrival_us: u64, frame_index: i64) {
        let transit = arrival_us as i64 - frame_index * FRAME_US as i64;
        self.samples.push_back((arrival_us, transit));
        self.history.push_back(transit);
        if self.history.len() > CLEAN_HISTORY {
            self.history.pop_front();
        }
        while let Some(&(oldest, _)) = self.samples.front() {
            if arrival_us.saturating_sub(oldest) > WINDOW_US || self.samples.len() > MAX_SAMPLES {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        self.scratch.clear();
        self.scratch
            .extend(self.samples.iter().map(|&(_, transit)| transit));
        let fastest = self.scratch.iter().copied().min().unwrap_or(transit);
        let p95_index = (self.scratch.len() * 95).div_ceil(100) - 1;
        let (_, p95, _) = self.scratch.select_nth_unstable(p95_index);
        let jitter = (*p95 - fastest) as u64;
        self.target_us = (jitter + FRAME_US).clamp(MIN_TARGET_US, MAX_TARGET_US);
    }

    /// Every recent arrival was on time, so no buffering beyond the target has
    /// been needed.
    pub(crate) fn is_clean(&self) -> bool {
        let fastest = self.history.iter().min();
        let slowest = self.history.iter().max();
        self.history.len() == CLEAN_HISTORY
            && fastest
                .zip(slowest)
                .is_some_and(|(fast, slow)| slow - fast <= CLEAN_SPREAD_US)
    }

    pub(crate) fn target_frames(&self) -> usize {
        self.target_us.div_ceil(FRAME_US) as usize
    }

    pub(crate) fn target_ms(&self) -> u16 {
        (self.target_us / 1_000) as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_arrivals_keep_the_minimum_target() {
        let mut jitter = JitterEstimator::new();
        for i in 0..300 {
            jitter.record(5_000 + i as u64 * FRAME_US, i);
        }
        assert_eq!(jitter.target_ms(), 10);
        assert_eq!(jitter.target_frames(), 1);
    }

    #[test]
    fn target_follows_the_95th_percentile_and_forgets_after_two_seconds() {
        let mut jitter = JitterEstimator::new();
        // Every tenth packet is 30 ms late: 10 % of samples, above the 5 % cut.
        for i in 0..200i64 {
            let late = if i % 10 == 0 { 30_000 } else { 0 };
            jitter.record(5_000 + i as u64 * FRAME_US + late, i);
        }
        assert_eq!(jitter.target_ms(), 40);
        assert_eq!(jitter.target_frames(), 4);
        // 2 s of clean arrivals push every late sample out of the window.
        for i in 200..401i64 {
            jitter.record(5_000 + i as u64 * FRAME_US, i);
        }
        assert_eq!(jitter.target_ms(), 10);
    }

    #[test]
    fn rare_outliers_and_huge_spikes_stay_bounded() {
        let mut jitter = JitterEstimator::new();
        for i in 0..200i64 {
            let late = if i % 50 == 0 { 30_000 } else { 0 };
            jitter.record(5_000 + i as u64 * FRAME_US + late, i);
        }
        assert_eq!(
            jitter.target_ms(),
            10,
            "2 % outliers sit above the 95th percentile"
        );
        for i in 200..300i64 {
            jitter.record(5_000 + i as u64 * FRAME_US + 500_000 * (i % 2) as u64, i);
        }
        assert_eq!(jitter.target_ms(), 60);
    }
}
