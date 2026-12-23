//! Decides when the macOS host rebuilds its audio capture. ScreenCaptureKit hands out audio
//! buffers without a break, silent ones too, whatever the screen does. When coreaudiod restarts
//! they stop for good and nothing reports an error, so a gap is the only sign.

use std::time::{Duration, Instant};

/// Buffers come every 20 ms; this long without one means the capture is dead.
const STALL: Duration = Duration::from_secs(1);
/// Wait after the first attempt that brought no sound; doubles with each further one.
const FIRST_RETRY: Duration = Duration::from_millis(500);
/// About a minute of attempts in total.
const MAX_ATTEMPTS: u32 = 8;
/// Sound for this long makes the next stall a new incident.
const HEALTHY: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StallAction {
    Wait,
    /// Rebuild the capture now; the number of this attempt.
    Restart(u32),
    /// The last attempt brought nothing either. Reported once.
    GiveUp,
}

#[derive(Debug, Default)]
pub(crate) struct AudioStall {
    /// Last buffer; none until the first, so a host without audio is left alone.
    last_audio: Option<Instant>,
    /// Start of the current unbroken run of buffers.
    flowing_since: Option<Instant>,
    attempts: u32,
    next_attempt: Option<Instant>,
    gave_up: bool,
}

impl AudioStall {
    /// Records a buffer. True when it ends a stall that needed a restart.
    pub(crate) fn on_audio(&mut self, now: Instant) -> bool {
        self.last_audio = Some(now);
        let recovered = self.flowing_since.is_none() && self.attempts > 0;
        let since = *self.flowing_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= HEALTHY {
            self.attempts = 0;
            self.gave_up = false;
        }
        recovered
    }

    pub(crate) fn poll(&mut self, now: Instant) -> StallAction {
        let Some(last) = self.last_audio else {
            return StallAction::Wait;
        };
        if now.saturating_duration_since(last) < STALL {
            return StallAction::Wait;
        }
        self.flowing_since = None;
        if self.gave_up || self.next_attempt.is_some_and(|at| now < at) {
            return StallAction::Wait;
        }
        if self.attempts == MAX_ATTEMPTS {
            self.gave_up = true;
            return StallAction::GiveUp;
        }
        self.attempts += 1;
        StallAction::Restart(self.attempts)
    }

    /// The attempt [`Self::poll`] asked for is over, whether or not the capture started.
    pub(crate) fn attempted(&mut self, now: Instant) {
        self.next_attempt = Some(now + FIRST_RETRY * 2_u32.pow(self.attempts.saturating_sub(1)));
    }

    /// How long the audio thread may block for the next buffer without missing a stall.
    pub(crate) fn poll_interval(&self) -> Duration {
        if self.last_audio.is_some() && !self.gave_up {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUFFER: Duration = Duration::from_millis(20);

    /// Feeds buffers for `length`, polling as the audio thread does; returns the time after it.
    fn play(stall: &mut AudioStall, from: Instant, length: Duration) -> Instant {
        let mut now = from;
        while now < from + length {
            stall.on_audio(now);
            now += BUFFER;
            assert_eq!(stall.poll(now), StallAction::Wait);
        }
        now
    }

    /// Polls without a buffer until something other than `Wait` comes, for at most `limit`.
    fn next_action(
        stall: &mut AudioStall,
        from: Instant,
        limit: Duration,
    ) -> Option<(Instant, StallAction)> {
        let mut now = from;
        while now < from + limit {
            match stall.poll(now) {
                StallAction::Wait => now += Duration::from_millis(100),
                action => return Some((now, action)),
            }
        }
        None
    }

    #[test]
    fn buffers_without_a_break_never_restart_the_capture() {
        let mut stall = AudioStall::default();
        play(&mut stall, Instant::now(), Duration::from_secs(600));
    }

    #[test]
    fn a_host_that_never_had_audio_is_left_alone() {
        let mut stall = AudioStall::default();
        let hour = Duration::from_secs(3600);
        assert_eq!(next_action(&mut stall, Instant::now(), hour), None);
        assert_eq!(stall.poll_interval(), Duration::from_secs(1));
    }

    #[test]
    fn a_stall_restarts_fast_and_again_when_the_service_was_not_ready() {
        let mut stall = AudioStall::default();
        let stopped = play(&mut stall, Instant::now(), Duration::from_secs(1));
        assert!(stall.poll_interval() < STALL);
        let (first, action) = next_action(&mut stall, stopped, Duration::from_secs(2)).unwrap();
        assert_eq!(action, StallAction::Restart(1));
        stall.attempted(first);
        let (second, action) = next_action(&mut stall, first, Duration::from_secs(2)).unwrap();
        assert_eq!(action, StallAction::Restart(2));
        assert!(second - stopped < Duration::from_secs(2));
        stall.attempted(second);
        assert!(stall.on_audio(second + BUFFER), "the return is reported");
        assert!(!stall.on_audio(second + BUFFER * 2), "once");
    }

    #[test]
    fn missing_audio_ends_the_attempts_after_a_growing_wait() {
        let mut stall = AudioStall::default();
        let mut now = play(&mut stall, Instant::now(), Duration::from_secs(1));
        let mut waits = Vec::new();
        for attempt in 1..=MAX_ATTEMPTS {
            let (at, action) = next_action(&mut stall, now, Duration::from_secs(60)).unwrap();
            assert_eq!(action, StallAction::Restart(attempt));
            waits.push(at - now);
            stall.attempted(at);
            now = at;
        }
        assert!(waits[1..].windows(2).all(|pair| pair[0] < pair[1]));
        let (at, action) = next_action(&mut stall, now, Duration::from_secs(120)).unwrap();
        assert_eq!(action, StallAction::GiveUp);
        assert_eq!(next_action(&mut stall, at, Duration::from_secs(3600)), None);
        assert_eq!(stall.poll_interval(), Duration::from_secs(1));
    }

    #[test]
    fn a_stall_after_steady_sound_starts_over() {
        let mut stall = AudioStall::default();
        let mut now = Instant::now();
        for _ in 0..MAX_ATTEMPTS * 2 {
            let stopped = play(&mut stall, now, HEALTHY + BUFFER * 2);
            let (at, action) = next_action(&mut stall, stopped, Duration::from_secs(2)).unwrap();
            assert_eq!(action, StallAction::Restart(1));
            stall.attempted(at);
            now = at;
        }
    }

    #[test]
    fn sound_that_keeps_breaking_off_does_not_restart_forever() {
        let mut stall = AudioStall::default();
        let mut now = Instant::now();
        let mut restarts = 0;
        loop {
            let stopped = play(&mut stall, now, Duration::from_millis(200));
            let (at, action) = next_action(&mut stall, stopped, Duration::from_secs(120)).unwrap();
            if action == StallAction::GiveUp {
                break;
            }
            restarts += 1;
            stall.attempted(at);
            now = at;
        }
        assert_eq!(restarts, MAX_ATTEMPTS);
    }
}
