//! Hybrid logical clock `(wallMs, counter, deviceId)` for shared browser sync records.
//!
//! Each device persists its own [`HlcClock`]. A local edit is always stamped strictly above
//! both the local clock and the current stamp of the register it changes, so a peer whose wall
//! clock is a year ahead cannot freeze an object. Receiving a remote stamp advances the local
//! clock at most to `now_ms + MAX_CLOCK_DRIFT_MS` (24 hours), bounding clock contagion across
//! unrelated records.

use std::cmp::Ordering;

use serde::{Deserialize, Serialize};

/// Maximum amount a received remote stamp may advance this device's local HLC past `now_ms`.
pub const MAX_CLOCK_DRIFT_MS: i64 = 24 * 60 * 60 * 1_000;

/// One hybrid logical clock timestamp `(wallMs, counter, deviceId)`.
///
/// Ordered lexicographically by `(wall_ms, counter, device_id)`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HlcStamp {
    pub wall_ms: i64,
    pub counter: u32,
    pub device_id: String,
}

impl HlcStamp {
    #[must_use]
    pub fn new(wall_ms: i64, counter: u32, device_id: impl Into<String>) -> Self {
        Self {
            wall_ms,
            counter,
            device_id: device_id.into(),
        }
    }

    #[must_use]
    pub fn zero() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.wall_ms == 0 && self.counter == 0 && self.device_id.is_empty()
    }

    /// Whether the stamp is structurally valid for a synced record.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.wall_ms >= 0
            && self.wall_ms < i64::MAX
            && !self.device_id.is_empty()
            && self.device_id.len() <= 128
    }

    /// Produces a stamp owned by `device_id` strictly greater than `self`.
    #[must_use]
    pub(crate) fn successor(&self, device_id: &str) -> Self {
        if let Some(next_counter) = self.counter.checked_add(1) {
            Self {
                wall_ms: self.wall_ms,
                counter: next_counter,
                device_id: device_id.to_string(),
            }
        } else {
            Self {
                wall_ms: self.wall_ms.saturating_add(1),
                counter: 0,
                device_id: device_id.to_string(),
            }
        }
    }
}

impl Ord for HlcStamp {
    fn cmp(&self, other: &Self) -> Ordering {
        self.wall_ms
            .cmp(&other.wall_ms)
            .then_with(|| self.counter.cmp(&other.counter))
            .then_with(|| self.device_id.cmp(&other.device_id))
    }
}

impl PartialOrd for HlcStamp {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Per-device persisted hybrid logical clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HlcClock {
    pub wall_ms: i64,
    pub counter: u32,
    pub device_id: String,
}

impl HlcClock {
    #[must_use]
    pub fn new(device_id: impl Into<String>) -> Self {
        Self {
            wall_ms: 0,
            counter: 0,
            device_id: device_id.into(),
        }
    }

    #[must_use]
    pub fn from_parts(wall_ms: i64, counter: u32, device_id: impl Into<String>) -> Self {
        Self {
            wall_ms: wall_ms.max(0),
            counter,
            device_id: device_id.into(),
        }
    }

    #[must_use]
    pub fn stamp(&self) -> HlcStamp {
        HlcStamp {
            wall_ms: self.wall_ms,
            counter: self.counter,
            device_id: self.device_id.clone(),
        }
    }

    /// Advances the local clock for a new local event at `now_ms`.
    pub fn tick(&mut self, now_ms: i64) -> HlcStamp {
        self.tick_above(now_ms, None)
    }

    /// Produces a stamp strictly above both this device's local clock and `current` (the current
    /// stamp of the register being modified).
    ///
    /// If `current` is more than [`MAX_CLOCK_DRIFT_MS`] ahead of `now_ms` (for example from a
    /// peer whose clock is a year ahead), the returned stamp still beats `current` so the record
    /// is never frozen, while this device's persisted clock only advances up to
    /// `now_ms + MAX_CLOCK_DRIFT_MS`.
    pub fn tick_above(&mut self, now_ms: i64, current: Option<&HlcStamp>) -> HlcStamp {
        let now_ms = now_ms.max(0);
        if now_ms > self.wall_ms {
            self.wall_ms = now_ms;
            self.counter = 0;
        } else {
            self.increment_counter();
        }
        let local_stamp = self.stamp();
        let Some(current) = current else {
            return local_stamp;
        };
        if local_stamp > *current {
            return local_stamp;
        }
        let bumped = current.successor(&self.device_id);
        let cap = now_ms.saturating_add(MAX_CLOCK_DRIFT_MS);
        if bumped.wall_ms <= cap {
            self.wall_ms = bumped.wall_ms;
            self.counter = bumped.counter;
        } else if self.wall_ms < cap {
            self.wall_ms = cap;
            self.counter = 0;
        }
        bumped
    }

    /// Observes a remote stamp, moving this device's local clock forward to stay causal while
    /// capping any advance at `now_ms + MAX_CLOCK_DRIFT_MS`.
    pub fn receive(&mut self, remote: &HlcStamp, now_ms: i64) {
        let now_ms = now_ms.max(0);
        let cap = now_ms.saturating_add(MAX_CLOCK_DRIFT_MS);
        let clamped_remote_wall = remote.wall_ms.max(0).min(cap);
        let prev_wall = self.wall_ms;

        if now_ms > prev_wall && now_ms > clamped_remote_wall {
            self.wall_ms = now_ms;
            self.counter = 0;
            return;
        }

        if clamped_remote_wall < prev_wall {
            // Local clock is already strictly ahead of the remote stamp's wall time.
            return;
        }

        if remote.wall_ms > cap {
            // Remote wall clock exceeds the 24-hour drift cap: move at most to `cap`.
            if cap > prev_wall {
                self.wall_ms = cap;
                self.counter = 0;
            }
            return;
        }

        // Unclamped remote stamp with `remote.wall_ms >= prev_wall` and `remote.wall_ms >= now_ms`.
        if remote.wall_ms == prev_wall {
            let max_counter = self.counter.max(remote.counter);
            if let Some(next_counter) = max_counter.checked_add(1) {
                self.counter = next_counter;
            } else if self.wall_ms < cap {
                self.wall_ms = self.wall_ms.saturating_add(1);
                self.counter = 0;
            } else {
                self.counter = u32::MAX;
            }
        } else {
            self.wall_ms = remote.wall_ms;
            if let Some(next_counter) = remote.counter.checked_add(1) {
                self.counter = next_counter;
            } else if self.wall_ms < cap {
                self.wall_ms = self.wall_ms.saturating_add(1);
                self.counter = 0;
            } else {
                self.counter = u32::MAX;
            }
        }
    }

    /// Observes every stamp in `stamps` at `now_ms`.
    pub fn receive_all<'a>(&mut self, stamps: impl IntoIterator<Item = &'a HlcStamp>, now_ms: i64) {
        for stamp in stamps {
            self.receive(stamp, now_ms);
        }
    }

    fn increment_counter(&mut self) {
        if let Some(next_counter) = self.counter.checked_add(1) {
            self.counter = next_counter;
        } else {
            self.wall_ms = self.wall_ms.saturating_add(1);
            self.counter = 0;
        }
    }
}
