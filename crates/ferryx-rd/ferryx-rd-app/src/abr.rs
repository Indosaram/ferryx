use std::time::{Duration, Instant};

/// Loss above this ratio (frame or chunk) is congestion.
const LOSS_THRESHOLD: f64 = 0.05;
/// One-way delay growing faster than this (ms of queueing per second) is overuse.
const DELAY_GRADIENT_OVERUSE_MS_PER_S: f64 = 10.0;
/// Delay growing faster than this blocks increases without forcing a decrease.
const DELAY_GRADIENT_HOLD_MS_PER_S: f64 = 2.0;
/// Relay TCP/TLS tunnels see routine pacing jitter; require a stronger slope before
/// treating delay growth as congestion or holding recovery.
const RELAY_DELAY_GRADIENT_OVERUSE_MS_PER_S: f64 = 15.0;
const RELAY_DELAY_GRADIENT_HOLD_MS_PER_S: f64 = 5.0;
/// On a relayed TCP/TLS tunnel, delay-only overuse must persist this long before
/// cutting bitrate, so brief TCP/VPN stalls do not slash quality on 0% loss.
const RELAY_DELAY_OVERUSE_SUSTAIN: Duration = Duration::from_millis(600);
/// Below this fraction of the target bitrate with no packet loss, the encoder is
/// app-limited (quiet desktop) rather than saturating the path.
const APP_LIMITED_RECEIVE_RATIO: f64 = 0.5;
/// Multiplicative fast decrease applied to the current target.
const REDUCTION_FACTOR: f64 = 0.75;
/// Under overuse the target never exceeds this fraction of the measured receive rate.
const RECEIVE_RATE_DECREASE_FACTOR: f64 = 0.85;
/// A receive-rate cap never cuts deeper than this fraction of the current
/// target in one step, so an app-limited (idle screen) measurement cannot
/// collapse the bitrate.
const MAX_SINGLE_DECREASE: f64 = 0.5;
/// The last-known-good ceiling sits this far below the rate that congested.
const LAST_KNOWN_GOOD_FACTOR: f64 = 0.9;
/// Recovery ramp: +25% per second of uncongested signals on direct paths,
/// still bounded by `last_known_good` until [`PROBE_AFTER`] and by receive-rate headroom.
const RECOVERY_FACTOR: f64 = 1.25;
/// Relayed recovery climbs at the same +25%/sec pace once transient tunnel jitter clears.
const RELAY_RECOVERY_FACTOR: f64 = 1.25;
const RECOVERY_INTERVAL: Duration = Duration::from_secs(1);
/// A previously congested rate is only a temporary ceiling. Probe beyond it
/// after three seconds of continuously clean signals, still receive-rate bounded.
const PROBE_AFTER: Duration = Duration::from_secs(3);
/// Increases never outrun what the network demonstrably delivers by more than this.
const RECEIVE_RATE_INCREASE_HEADROOM: f64 = 1.5;
/// Minimum spacing between two fast decreases, so one congestion episode seen
/// through a multi-second loss window is not punished repeatedly.
const DECREASE_HOLD: Duration = Duration::from_secs(1);

/// What the receiver measured for one evaluation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AbrSignals {
    /// Worst of frame and chunk loss, `0.0..=1.0`.
    pub loss_ratio: f64,
    /// One-way network delay slope; positive means queues are building. Viewer decode and
    /// presentation waits are not part of it.
    pub delay_gradient_ms_per_s: f64,
    /// Measured media receive rate in bits per second.
    pub receive_rate_bps: Option<f64>,
    /// The host reported a still screen, so little or no video is expected. Never inferred from
    /// missing frames, which are also what a congested path looks like.
    pub video_idle: bool,
}

/// Transport profile guiding ABR sensitivity to TCP relay jitter and app-limited idle traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AbrProfile {
    #[default]
    Direct,
    Relay,
}

/// Adaptive bitrate controller: loss and delay-gradient fast decrease,
/// conservative recovery bounded by receive rate (on direct paths) and a last-known-good ceiling.
#[derive(Debug, Clone)]
pub struct AbrController {
    current_bitrate: i32,
    min_bitrate: i32,
    max_bitrate: i32,
    last_known_good: i32,
    profile: AbrProfile,
    stable_since: Option<Instant>,
    delay_overuse_since: Option<Instant>,
    last_change: Option<Instant>,
    last_decrease: Option<Instant>,
}

impl AbrController {
    pub fn new(initial_bitrate: i32, min_bitrate: i32, max_bitrate: i32) -> Self {
        Self::with_profile(
            initial_bitrate,
            min_bitrate,
            max_bitrate,
            AbrProfile::Direct,
        )
    }

    pub fn with_profile(
        initial_bitrate: i32,
        min_bitrate: i32,
        max_bitrate: i32,
        profile: AbrProfile,
    ) -> Self {
        assert!(min_bitrate > 0);
        assert!(min_bitrate <= initial_bitrate && initial_bitrate <= max_bitrate);
        Self {
            current_bitrate: initial_bitrate,
            min_bitrate,
            max_bitrate,
            last_known_good: initial_bitrate,
            profile,
            stable_since: None,
            delay_overuse_since: None,
            last_change: None,
            last_decrease: None,
        }
    }

    pub fn profile(&self) -> AbrProfile {
        self.profile
    }

    pub fn set_profile(&mut self, profile: AbrProfile) {
        if self.profile != profile {
            self.profile = profile;
            self.delay_overuse_since = None;
        }
    }

    pub fn current_bitrate(&self) -> i32 {
        self.current_bitrate
    }

    /// Ceiling that recovery climbs back to before probing higher.
    pub fn last_known_good(&self) -> i32 {
        self.last_known_good
    }

    /// Evaluates measured signals, freezing adaptation while the video is idle on either
    /// profile: a receive rate near zero then says nothing about the path, so it neither
    /// lowers the bitrate nor counts as the quiet period that lets it climb. Loss stays
    /// evidence of a bad path, but is judged without the meaningless receive rate.
    pub fn evaluate_stream(&mut self, signals: AbrSignals, now: Instant) -> Option<i32> {
        if !signals.video_idle {
            return self.evaluate_signals(
                signals.loss_ratio,
                signals.delay_gradient_ms_per_s,
                signals.receive_rate_bps,
                now,
            );
        }
        if signals.loss_ratio > LOSS_THRESHOLD {
            return self.evaluate_signals(signals.loss_ratio, 0.0, None, now);
        }
        self.stable_since = None;
        self.delay_overuse_since = None;
        None
    }

    /// Loss-only evaluation: `evaluate_signals(loss_ratio, 0.0, None, now)`.
    pub fn evaluate(&mut self, loss_ratio: f64, now: Instant) -> Option<i32> {
        self.evaluate_signals(loss_ratio, 0.0, None, now)
    }

    /// Returns a new target bitrate when a control update must be emitted.
    ///
    /// - `loss_ratio`: worst of frame and chunk loss, `0.0..=1.0`.
    /// - `delay_gradient_ms_per_s`: one-way delay slope; positive means queues
    ///   are building. Pass `0.0` when unknown.
    /// - `receive_rate_bps`: measured media receive rate in bits per second.
    pub fn evaluate_signals(
        &mut self,
        loss_ratio: f64,
        delay_gradient_ms_per_s: f64,
        receive_rate_bps: Option<f64>,
        now: Instant,
    ) -> Option<i32> {
        let receive_rate_bps = receive_rate_bps.filter(|rate| rate.is_finite() && *rate >= 0.0);
        if loss_ratio > LOSS_THRESHOLD {
            self.stable_since = None;
            self.delay_overuse_since = None;
            return self.decrease(receive_rate_bps, true, now);
        }

        let (overuse_threshold, hold_threshold, recovery_factor) = match self.profile {
            AbrProfile::Direct => (
                DELAY_GRADIENT_OVERUSE_MS_PER_S,
                DELAY_GRADIENT_HOLD_MS_PER_S,
                RECOVERY_FACTOR,
            ),
            AbrProfile::Relay => (
                RELAY_DELAY_GRADIENT_OVERUSE_MS_PER_S,
                RELAY_DELAY_GRADIENT_HOLD_MS_PER_S,
                RELAY_RECOVERY_FACTOR,
            ),
        };

        if delay_gradient_ms_per_s > overuse_threshold {
            self.stable_since = None;
            if self.profile == AbrProfile::Relay {
                let since = *self.delay_overuse_since.get_or_insert(now);
                if now.saturating_duration_since(since) < RELAY_DELAY_OVERUSE_SUSTAIN {
                    return None;
                }
            }
            return self.decrease(receive_rate_bps, false, now);
        }
        self.delay_overuse_since = None;

        if delay_gradient_ms_per_s > hold_threshold {
            self.stable_since = None;
            return None;
        }

        // Recover conservatively first, then probe toward the user cap once
        // the path has stayed clean long enough to outlive a congestion burst.
        let stable_since = *self.stable_since.get_or_insert(now);
        let since = self
            .last_change
            .map_or(stable_since, |c| c.max(stable_since));
        if now.saturating_duration_since(since) < RECOVERY_INTERVAL {
            return None;
        }
        let mut ceiling = if now.saturating_duration_since(stable_since) >= PROBE_AFTER {
            self.max_bitrate
        } else {
            self.last_known_good.min(self.max_bitrate)
        };
        if self.profile == AbrProfile::Direct {
            if let Some(rate) = receive_rate_bps {
                let headroom = (rate * RECEIVE_RATE_INCREASE_HEADROOM).min(i32::MAX as f64);
                ceiling = ceiling.min((headroom as i32).max(self.current_bitrate));
            }
        }
        if self.current_bitrate >= ceiling {
            return None;
        }
        let raw_step = match self.profile {
            AbrProfile::Direct => (self.current_bitrate as f64 * recovery_factor).ceil() as i32,
            AbrProfile::Relay => (self.current_bitrate as f64 * recovery_factor).round() as i32,
        };
        let step = raw_step.max(self.current_bitrate.saturating_add(1));
        self.update(step.min(ceiling), now)
    }

    fn decrease(
        &mut self,
        receive_rate_bps: Option<f64>,
        has_loss: bool,
        now: Instant,
    ) -> Option<i32> {
        if self
            .last_decrease
            .is_some_and(|at| now.saturating_duration_since(at) < DECREASE_HOLD)
        {
            return None;
        }
        let current = self.current_bitrate as f64;
        let mut target = current * REDUCTION_FACTOR;
        let mut delivered = current;
        let app_limited = self.profile == AbrProfile::Relay
            && !has_loss
            && receive_rate_bps.is_some_and(|rate| rate < current * APP_LIMITED_RECEIVE_RATIO);
        if !app_limited {
            if let Some(rate) = receive_rate_bps {
                delivered = delivered.min(rate);
                target = target
                    .min((rate * RECEIVE_RATE_DECREASE_FACTOR).max(current * MAX_SINGLE_DECREASE));
            }
        }
        let target = (target as i32).max(self.min_bitrate);
        self.last_known_good =
            ((delivered * LAST_KNOWN_GOOD_FACTOR) as i32).clamp(target, self.max_bitrate);
        self.last_decrease = Some(now);
        self.update(target, now)
    }

    fn update(&mut self, target: i32, now: Instant) -> Option<i32> {
        if target == self.current_bitrate {
            return None;
        }
        self.current_bitrate = target;
        self.last_change = Some(now);
        Some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: i32 = 1_000_000;

    #[test]
    fn delay_gradient_overuse_triggers_fast_decrease_once_per_hold() {
        let start = Instant::now();
        let mut abr = AbrController::new(8 * M, M, 20 * M);
        assert_eq!(abr.evaluate_signals(0.0, 25.0, None, start), Some(6 * M));
        let half = start + Duration::from_millis(500);
        assert_eq!(abr.evaluate_signals(0.0, 25.0, None, half), None);
        let later = start + Duration::from_secs(1);
        assert_eq!(
            abr.evaluate_signals(0.0, 25.0, None, later),
            Some(4_500_000)
        );
    }

    #[test]
    fn decrease_uses_receive_rate_and_sets_last_known_good() {
        let start = Instant::now();
        let mut abr = AbrController::new(8 * M, M, 20 * M);
        assert_eq!(
            abr.evaluate_signals(0.2, 0.0, Some(5_000_000.0), start),
            Some(4_250_000)
        );
        assert_eq!(abr.last_known_good(), 4_500_000);

        // An app-limited near-zero rate cannot cut below half in one step.
        let mut abr = AbrController::new(8 * M, M, 20 * M);
        assert_eq!(
            abr.evaluate_signals(0.2, 0.0, Some(10_000.0), start),
            Some(4 * M)
        );
    }

    #[test]
    fn recovery_climbs_twenty_five_percent_per_second_to_last_known_good_then_probes() {
        let start = Instant::now();
        let mut abr = AbrController::new(8 * M, M, 20 * M);
        assert_eq!(
            abr.evaluate_signals(0.5, 0.0, Some(8e6), start),
            Some(6 * M)
        );
        assert_eq!(abr.last_known_good(), 7_200_000);
        let at = |s| start + Duration::from_secs(s);
        assert_eq!(abr.evaluate_signals(0.0, 0.0, None, at(1)), None);
        // 6M * 1.25 = 7.5M, capped at last_known_good (7.2M) until PROBE_AFTER (3s).
        assert_eq!(abr.evaluate_signals(0.0, 0.0, None, at(2)), Some(7_200_000));
        assert_eq!(abr.evaluate_signals(0.0, 0.0, None, at(3)), None);
        // At 3s of continuous stability (at(4) - at(1) == 3s), probe beyond last_known_good.
        assert_eq!(abr.evaluate_signals(0.0, 0.0, None, at(4)), Some(9_000_000));
        for second in 5..12 {
            abr.evaluate_signals(0.0, 0.0, None, at(second));
        }
        assert_eq!(abr.current_bitrate(), 20 * M);
    }

    #[test]
    fn hold_zone_blocks_recovery_without_decreasing() {
        let start = Instant::now();
        let mut abr = AbrController::new(8 * M, M, 20 * M);
        assert_eq!(abr.evaluate(0.5, start), Some(6 * M));
        for second in 1..10 {
            let now = start + Duration::from_secs(second);
            assert_eq!(abr.evaluate_signals(0.0, 5.0, None, now), None);
        }
        assert_eq!(abr.current_bitrate(), 6 * M);
    }

    #[test]
    fn recovery_is_capped_by_receive_rate_headroom() {
        let start = Instant::now();
        let mut abr = AbrController::new(8 * M, M, 20 * M);
        assert_eq!(abr.evaluate(0.5, start), Some(6 * M));
        let rate = Some(4_100_000.0);
        abr.evaluate_signals(0.0, 0.0, rate, start + Duration::from_secs(1));
        assert_eq!(
            abr.evaluate_signals(0.0, 0.0, rate, start + Duration::from_secs(2)),
            Some(6_150_000)
        );
        assert_eq!(
            abr.evaluate_signals(0.0, 0.0, rate, start + Duration::from_secs(3)),
            None
        );
    }

    #[test]
    fn relay_debounces_transient_delay_spike_without_decreasing() {
        let start = Instant::now();
        let mut abr = AbrController::with_profile(20 * M, 1_500_000, 50 * M, AbrProfile::Relay);
        let idle_rate = Some(1_080_000.0);
        assert_eq!(abr.evaluate_signals(0.0, 25.0, idle_rate, start), None);
        assert_eq!(
            abr.evaluate_signals(0.0, 25.0, idle_rate, start + Duration::from_millis(200)),
            None
        );
        assert_eq!(
            abr.evaluate_signals(0.0, 25.0, idle_rate, start + Duration::from_millis(400)),
            None
        );
        // Spike settles before the sustain window: bitrate stays intact and timer resets.
        assert_eq!(
            abr.evaluate_signals(0.0, 3.0, idle_rate, start + Duration::from_millis(600)),
            None
        );
        assert_eq!(
            abr.evaluate_signals(0.0, 25.0, idle_rate, start + Duration::from_millis(800)),
            None
        );
        assert_eq!(abr.current_bitrate(), 20 * M);
    }

    #[test]
    fn relay_sustained_app_limited_overuse_avoids_cliff_and_recovers() {
        let start = Instant::now();
        let mut abr = AbrController::with_profile(20 * M, 1_500_000, 20 * M, AbrProfile::Relay);
        let idle_rate = Some(1_000_000.0);
        assert_eq!(abr.evaluate_signals(0.0, 25.0, idle_rate, start), None);
        assert_eq!(
            abr.evaluate_signals(0.0, 25.0, idle_rate, start + Duration::from_millis(600)),
            Some(15 * M)
        );
        // App-limited delay backoff trims by 0.75 (not 0.50) and keeps last_known_good near 18M.
        assert_eq!(abr.last_known_good(), 18 * M);

        // Mild relay jitter (3 ms/s <= 5 ms/s) and a quiet 1 Mbps desktop still allow recovery.
        let clean_start = start + Duration::from_secs(1);
        assert_eq!(abr.evaluate_signals(0.0, 3.0, idle_rate, clean_start), None);
        // 15M * 1.25 = 18.75M, capped at last_known_good (18M) until PROBE_AFTER (3s).
        assert_eq!(
            abr.evaluate_signals(0.0, 3.0, idle_rate, clean_start + Duration::from_secs(1)),
            Some(18 * M)
        );
        assert_eq!(
            abr.evaluate_signals(0.0, 3.0, idle_rate, clean_start + Duration::from_secs(2)),
            None
        );
        assert_eq!(
            abr.evaluate_signals(0.0, 3.0, idle_rate, clean_start + Duration::from_secs(3)),
            Some(20 * M)
        );
        assert_eq!(abr.current_bitrate(), 20 * M);
    }

    #[test]
    fn idle_video_freezes_both_profiles_and_does_not_count_as_a_clean_period() {
        for profile in [AbrProfile::Direct, AbrProfile::Relay] {
            let start = Instant::now();
            let at = |ms: u64| start + Duration::from_millis(ms);
            let mut abr = AbrController::with_profile(8 * M, M, 20 * M, profile);
            assert_eq!(abr.evaluate(0.5, start), Some(6 * M));
            // Receive rate collapses to zero and the last burst left a steep delay slope.
            let idle = |rate| AbrSignals {
                loss_ratio: 0.0,
                delay_gradient_ms_per_s: 500.0,
                receive_rate_bps: rate,
                video_idle: true,
            };
            for tick in 0..300 {
                let rate = (tick % 2 == 0).then_some(0.0);
                assert_eq!(
                    abr.evaluate_stream(idle(rate), at(2_000 + tick * 200)),
                    None
                );
            }
            assert_eq!(abr.current_bitrate(), 6 * M);
            // Recovery needs its usual second of clean video after the wake.
            let active = AbrSignals {
                loss_ratio: 0.0,
                delay_gradient_ms_per_s: 0.0,
                receive_rate_bps: Some(6e6),
                video_idle: false,
            };
            assert_eq!(abr.evaluate_stream(active, at(62_000)), None, "{profile:?}");
            assert!(
                abr.evaluate_stream(active, at(63_000)).is_some(),
                "{profile:?}"
            );
        }
    }

    #[test]
    fn loss_while_idle_backs_off_once_without_the_idle_receive_rate() {
        let mut abr = AbrController::new(8 * M, M, 20 * M);
        let signals = AbrSignals {
            loss_ratio: 0.5,
            delay_gradient_ms_per_s: 0.0,
            receive_rate_bps: Some(0.0),
            video_idle: true,
        };
        assert_eq!(abr.evaluate_stream(signals, Instant::now()), Some(6 * M));
    }

    #[test]
    fn relay_real_packet_loss_still_decreases_immediately() {
        let start = Instant::now();
        let mut abr = AbrController::with_profile(8 * M, M, 20 * M, AbrProfile::Relay);
        assert_eq!(
            abr.evaluate_signals(0.2, 0.0, Some(5_000_000.0), start),
            Some(4_250_000)
        );
        assert_eq!(abr.last_known_good(), 4_500_000);
    }

    #[test]
    fn transient_wan_loss_recovers_within_ten_seconds_and_backs_off_immediately_on_relapse() {
        let start = Instant::now();
        let mut abr = AbrController::new(20 * M, 1_500_000, 20 * M);
        // Simulated Wi-Fi roam drops bitrate sharply from 20 Mbps down to ~3.4 Mbps.
        for step in 0..3 {
            let now = start + Duration::from_secs(step);
            abr.evaluate_signals(0.25, 0.0, Some(4_000_000.0), now);
        }
        assert!(abr.current_bitrate() <= 4_000_000);

        // Clean network at 200 ms ABR tick recovers to 20 Mbps in <= 11 s (vs ~34 s previously).
        let clean_origin = start + Duration::from_secs(3);
        let mut recovered_at = None;
        for tick in 0..100 {
            let now = clean_origin + Duration::from_millis(tick * 200);
            abr.evaluate_signals(0.0, 0.0, None, now);
            if abr.current_bitrate() == 20 * M {
                recovered_at = Some(Duration::from_millis(tick * 200));
                break;
            }
        }
        let recovered_at = recovered_at.expect("must recover to 20 Mbps");
        assert!(
            recovered_at <= Duration::from_secs(11),
            "WAN recovery took too long: {recovered_at:?}"
        );

        // A renewed loss spike immediately cuts bitrate by REDUCTION_FACTOR (0.75).
        let relapse = clean_origin + recovered_at + Duration::from_secs(2);
        assert_eq!(abr.evaluate_signals(0.2, 0.0, None, relapse), Some(15 * M));
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_abr_wan_recovery_after_transient_loss() {
        let start = Instant::now();
        let mut abr = AbrController::new(20 * M, 1_500_000, 20 * M);
        for step in 0..10 {
            abr.evaluate_signals(
                0.3,
                0.0,
                Some(1_500_000.0),
                start + Duration::from_secs(step),
            );
        }
        let floor = abr.current_bitrate();
        let clean_origin = start + Duration::from_secs(10);
        let wall = Instant::now();
        let mut recovery_sim_ms = 0u64;
        for tick in 0..500_u64 {
            let now = clean_origin + Duration::from_millis(tick * 200);
            abr.evaluate_signals(0.0, 0.0, None, now);
            if abr.current_bitrate() == 20 * M {
                recovery_sim_ms = tick * 200;
                break;
            }
        }
        let elapsed = wall.elapsed();
        assert_eq!(abr.current_bitrate(), 20 * M);
        println!(
            "10WH_BENCH abr_wan_recovery floor_bps={} target_bps={} sim_recovery_ms={} wall_us={:.3}",
            floor,
            20 * M,
            recovery_sim_ms,
            elapsed.as_secs_f64() * 1_000_000.0
        );
    }
}
