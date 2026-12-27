//! Shared observer timing constants and defaults used by both the daemon's per-session observer
//! and confirmed delivery readiness checks.

use std::time::Duration;

pub const SESSION_HEARTBEAT_MS: i64 = 25_000;
pub const SESSION_STALE_MS: i64 = 45_000;

/// Output settling, quiet fallback and verified live-session heartbeat deadlines.
#[derive(Debug, Clone, Copy)]
pub struct ObserverTiming {
    pub debounce: Duration,
    pub quiet: Duration,
    pub heartbeat: Duration,
}

impl Default for ObserverTiming {
    fn default() -> Self {
        Self {
            debounce: Duration::from_millis(300),
            quiet: Duration::from_secs(8),
            heartbeat: Duration::from_millis(SESSION_HEARTBEAT_MS as u64),
        }
    }
}
