//! Process-growth circuit breaker (inspired by Orca's `process-growth-breaker`).
//!
//! Guards the daemon against runaway descendant fork storms (for example, recursive test runners
//! or misbehaving agent tool loops) by tracking the rate of change in total descendant process
//! count across daemon-owned sessions.
//!
//! Pure state machine: takes explicit monotonic timestamps (`now_ms`) and descendant counts so
//! every threshold, sustain window, rising-sample requirement, and cooldown recovery path is
//! deterministically unit-tested across all platforms without spawning real processes.

use serde::{Deserialize, Serialize};

/// Wire / refusal code returned when the breaker trips and blocks new PTY or lane spawns.
pub const PROCESS_GROWTH_BREAKER_TRIPPED: &str = "PROCESS_GROWTH_BREAKER_TRIPPED";

/// Default absolute descendant count above which the breaker trips immediately on a rising edge.
pub const DEFAULT_HOST_ELEVATED_DESCENDANTS: u32 = 1_500;
/// Default sustained descendant growth rate (processes per second) that trips the breaker.
pub const DEFAULT_GROWTH_PER_SECOND: f64 = 40.0;
/// Default duration (ms) that rising growth must persist before tripping.
pub const DEFAULT_SUSTAIN_MS: u64 = 10_000;
/// Default minimum consecutive rising samples required before tripping on growth rate.
pub const DEFAULT_MIN_RISING_SAMPLES: u32 = 3;
/// Default cooldown (ms) after a trip before the breaker automatically resets if growth stops.
pub const DEFAULT_COOLDOWN_MS: u64 = 30_000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BreakerConfig {
    pub host_elevated_descendants: u32,
    pub growth_per_second: f64,
    pub sustain_ms: u64,
    pub min_rising_samples: u32,
    pub cooldown_ms: u64,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self {
            host_elevated_descendants: DEFAULT_HOST_ELEVATED_DESCENDANTS,
            growth_per_second: DEFAULT_GROWTH_PER_SECOND,
            sustain_ms: DEFAULT_SUSTAIN_MS,
            min_rising_samples: DEFAULT_MIN_RISING_SAMPLES,
            cooldown_ms: DEFAULT_COOLDOWN_MS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "state")]
pub enum BreakerStatus {
    Nominal,
    Tripped {
        reason: String,
        descendants: u32,
        growth_per_second: f64,
        tripped_at_ms: u64,
    },
}

impl BreakerStatus {
    pub fn is_tripped(&self) -> bool {
        matches!(self, Self::Tripped { .. })
    }
}

#[derive(Debug, Clone)]
pub struct ProcessGrowthBreaker {
    config: BreakerConfig,
    last_sample: Option<(u64, u32)>,
    surge_start: Option<(u64, u32)>,
    rising_samples: u32,
    status: BreakerStatus,
}

impl Default for ProcessGrowthBreaker {
    fn default() -> Self {
        Self::new(BreakerConfig::default())
    }
}

impl ProcessGrowthBreaker {
    pub fn new(config: BreakerConfig) -> Self {
        Self {
            config,
            last_sample: None,
            surge_start: None,
            rising_samples: 0,
            status: BreakerStatus::Nominal,
        }
    }

    pub fn status(&self) -> &BreakerStatus {
        &self.status
    }

    pub fn is_tripped(&self) -> bool {
        self.status.is_tripped()
    }

    /// Record a new `(now_ms, total_descendants)` observation and return the resulting status.
    pub fn observe(&mut self, now_ms: u64, descendants: u32) -> &BreakerStatus {
        // Recover from a prior trip once cooldown has elapsed and count is below the ceiling
        // and no longer rising.
        if let BreakerStatus::Tripped { tripped_at_ms, .. } = &self.status {
            let cooldown_elapsed = now_ms.saturating_sub(*tripped_at_ms) >= self.config.cooldown_ms;
            let not_rising = self
                .last_sample
                .is_none_or(|(_, prev)| descendants <= prev);
            if cooldown_elapsed
                && descendants < self.config.host_elevated_descendants
                && not_rising
            {
                self.status = BreakerStatus::Nominal;
                self.surge_start = None;
                self.rising_samples = 0;
            }
        }

        // Immediate ceiling trip if host descendants exceed the hard threshold.
        if descendants >= self.config.host_elevated_descendants {
            let rate = self.instantaneous_rate(now_ms, descendants);
            self.last_sample = Some((now_ms, descendants));
            if !self.status.is_tripped() {
                self.status = BreakerStatus::Tripped {
                    reason: format!(
                        "{PROCESS_GROWTH_BREAKER_TRIPPED}: descendant count {descendants} reached ceiling {}",
                        self.config.host_elevated_descendants
                    ),
                    descendants,
                    growth_per_second: rate,
                    tripped_at_ms: now_ms,
                };
            }
            return &self.status;
        }

        if let Some((prev_ms, prev_count)) = self.last_sample {
            if now_ms > prev_ms && descendants > prev_count {
                let (start_ms, start_count) =
                    *self.surge_start.get_or_insert((prev_ms, prev_count));
                self.rising_samples = self.rising_samples.saturating_add(1);
                let elapsed_ms = now_ms.saturating_sub(start_ms);
                let delta = descendants.saturating_sub(start_count) as f64;
                let rate = if elapsed_ms > 0 {
                    delta / (elapsed_ms as f64 / 1_000.0)
                } else {
                    0.0
                };
                if elapsed_ms >= self.config.sustain_ms
                    && self.rising_samples >= self.config.min_rising_samples
                    && rate >= self.config.growth_per_second
                    && !self.status.is_tripped()
                {
                    self.status = BreakerStatus::Tripped {
                        reason: format!(
                            "{PROCESS_GROWTH_BREAKER_TRIPPED}: sustained +{rate:.1} procs/s over {elapsed_ms}ms ({} rising samples)",
                            self.rising_samples
                        ),
                        descendants,
                        growth_per_second: rate,
                        tripped_at_ms: now_ms,
                    };
                }
            } else if descendants <= prev_count {
                self.surge_start = None;
                self.rising_samples = 0;
            }
        }

        self.last_sample = Some((now_ms, descendants));
        &self.status
    }

    fn instantaneous_rate(&self, now_ms: u64, descendants: u32) -> f64 {
        let Some((prev_ms, prev_count)) = self.last_sample else {
            return 0.0;
        };
        let dt_ms = now_ms.saturating_sub(prev_ms);
        if dt_ms == 0 || descendants <= prev_count {
            return 0.0;
        }
        (descendants - prev_count) as f64 / (dt_ms as f64 / 1_000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_fluctuations_stay_nominal() {
        let mut breaker = ProcessGrowthBreaker::default();
        assert!(!breaker.observe(0, 100).is_tripped());
        assert!(!breaker.observe(5_000, 150).is_tripped());
        assert!(!breaker.observe(10_000, 180).is_tripped());
        assert!(!breaker.observe(15_000, 120).is_tripped());
    }

    #[test]
    fn sustained_fork_storm_trips_after_sustain_window_and_min_samples() {
        let mut breaker = ProcessGrowthBreaker::default();
        assert!(!breaker.observe(0, 50).is_tripped());
        // +200 procs in 4s (50/s), only 1 rising sample & < 10s sustain -> nominal
        assert!(!breaker.observe(4_000, 250).is_tripped());
        // +200 procs in 4s (50/s), 2 rising samples & 8s < 10s -> nominal
        assert!(!breaker.observe(8_000, 450).is_tripped());
        // +200 procs in 4s (50/s), 3 rising samples & 12s >= 10s -> TRIPPED
        let status = breaker.observe(12_000, 650);
        assert!(status.is_tripped(), "expected trip, got {status:?}");
        if let BreakerStatus::Tripped { reason, .. } = status {
            assert!(reason.starts_with(PROCESS_GROWTH_BREAKER_TRIPPED));
        }
    }

    #[test]
    fn elevated_ceiling_trips_immediately() {
        let mut breaker = ProcessGrowthBreaker::default();
        assert!(!breaker.observe(0, 100).is_tripped());
        let status = breaker.observe(1_000, DEFAULT_HOST_ELEVATED_DESCENDANTS);
        assert!(status.is_tripped());
    }

    #[test]
    fn cooldown_resets_when_growth_stops() {
        let mut breaker = ProcessGrowthBreaker::default();
        breaker.observe(0, 100);
        assert!(breaker.observe(1_000, 1_600).is_tripped());
        // Still within 30s cooldown -> stays tripped even if count drops
        assert!(breaker.observe(15_000, 200).is_tripped());
        // After cooldown with non-rising count below ceiling -> nominal
        assert!(!breaker.observe(32_000, 180).is_tripped());
    }
}
