//! The schedule of the boot gateway restore while another listener holds the gateway port.
//!
//! A held port is not always a predecessor about to exit: on 2026-12-15 a predecessor's hung
//! forked child kept the listening fd for hours. A restore that gave up after a fixed budget
//! left the daemon without a gateway, so no relay client was published, the supervisor lease
//! never bound and the hub stood by silently. The restore therefore retries for the daemon's
//! lifetime on a capped backoff, and logs at a bounded rate.

use std::time::{Duration, Instant};

/// Delay before the first boot retry; it doubles after each failure up to [`MAX_DELAY`].
pub const FIRST_DELAY: Duration = Duration::from_secs(1);
/// The longest wait between two attempts.
pub(crate) const MAX_DELAY: Duration = Duration::from_secs(30);
/// A failure that repeats the previous error is logged at most this often.
pub const LOG_EVERY: Duration = Duration::from_secs(600);

/// Capped exponential backoff, and a log decision that names the first failure, any new
/// error, and a repeated error at most once per [`LOG_EVERY`].
#[derive(Debug)]
pub struct RestoreBackoff {
    next_delay: Duration,
    last_error: Option<String>,
    last_logged: Option<Instant>,
    failures: u64,
}

impl RestoreBackoff {
    pub fn new(first_delay: Duration) -> Self {
        Self {
            next_delay: first_delay.min(MAX_DELAY),
            last_error: None,
            last_logged: None,
            failures: 0,
        }
    }

    /// Records a failure at `now`: the delay before the next attempt, and whether to log it.
    pub fn on_failure(&mut self, error: &str, now: Instant) -> (Duration, bool) {
        self.failures += 1;
        let delay = self.next_delay;
        self.next_delay = (self.next_delay * 2).min(MAX_DELAY);
        let changed = self.last_error.as_deref() != Some(error);
        let due = self
            .last_logged
            .is_none_or(|logged| now.saturating_duration_since(logged) >= LOG_EVERY);
        let log = changed || due;
        if log {
            self.last_logged = Some(now);
        }
        if changed {
            self.last_error = Some(error.to_owned());
        }
        (delay, log)
    }

    pub fn failures(&self) -> u64 {
        self.failures
    }
}
