//! Process-wide attribution for each daemon's thirty-second work window.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::LazyLock;
use std::time::Instant;

use parking_lot::Mutex;

#[derive(Clone, Copy)]
pub enum Counter {
    LegacyStatusForwarded,
    LegacyStatusSuppressed,
    RemoteEventStatusSuppressed,
    ScreenUnchanged,
    ScreenDelta,
    ScreenWhole,
    ScreenWholeShortcut,
    ScreenLegacyThrottled,
    ScreenDiscontinuous,
    ScreenFull,
    /// A reference-chat screen read served from the hub's shared screen mirror, without an
    /// attach or a history replay.
    ScreenMirror,
    /// A hub-owned screen read that took the attach/replay path reserved for peer-owned
    /// sessions (evidence of the guard missing a hub-owned session).
    ScreenPeerReplay,
    /// A whole-history resume that replayed only because new output arrived.
    ScreenWholeReplay,
    /// A cached delta replay that had no retained mirror and fell back to a full attach.
    ScreenMirrorMiss,
}

const COUNTER_ORDER: [Counter; 14] = [
    Counter::LegacyStatusForwarded,
    Counter::LegacyStatusSuppressed,
    Counter::RemoteEventStatusSuppressed,
    Counter::ScreenUnchanged,
    Counter::ScreenDelta,
    Counter::ScreenWhole,
    Counter::ScreenWholeShortcut,
    Counter::ScreenLegacyThrottled,
    Counter::ScreenDiscontinuous,
    Counter::ScreenFull,
    Counter::ScreenMirror,
    Counter::ScreenPeerReplay,
    Counter::ScreenWholeReplay,
    Counter::ScreenMirrorMiss,
];

struct Window {
    started: Instant,
    attaches: HashMap<String, u64>,
}

struct Counters {
    snapshot_count: AtomicU64,
    snapshot_bytes: AtomicUsize,
    stream_count: AtomicU64,
    events: [AtomicU64; COUNTER_ORDER.len()],
    window: Mutex<Window>,
}

impl Counters {
    fn new() -> Self {
        Self {
            snapshot_count: AtomicU64::new(0),
            snapshot_bytes: AtomicUsize::new(0),
            stream_count: AtomicU64::new(0),
            events: [const { AtomicU64::new(0) }; COUNTER_ORDER.len()],
            window: Mutex::new(Window {
                started: Instant::now(),
                attaches: HashMap::new(),
            }),
        }
    }

    fn snapshot(&self, session_id: &str, bytes: usize) {
        let mut window = self.window.lock();
        self.snapshot_count.fetch_add(1, Ordering::Relaxed);
        self.snapshot_bytes.fetch_add(bytes, Ordering::Relaxed);
        *window.attaches.entry(session_id.to_owned()).or_default() += 1;
    }

    fn stream(&self, session_id: &str) {
        let mut window = self.window.lock();
        self.stream_count.fetch_add(1, Ordering::Relaxed);
        *window.attaches.entry(session_id.to_owned()).or_default() += 1;
    }

    fn increment(&self, counter: Counter) {
        self.events[counter as usize].fetch_add(1, Ordering::Relaxed);
    }

    fn take_summary_line(&self) -> Option<String> {
        let mut window = self.window.lock();
        let window_ms = window.started.elapsed().as_millis();
        window.started = Instant::now();
        let snapshots = self.snapshot_count.swap(0, Ordering::Relaxed);
        let bytes = self.snapshot_bytes.swap(0, Ordering::Relaxed);
        let streams = self.stream_count.swap(0, Ordering::Relaxed);
        let events =
            COUNTER_ORDER.map(|counter| self.events[counter as usize].swap(0, Ordering::Relaxed));
        let mut sessions: Vec<_> = std::mem::take(&mut window.attaches).into_iter().collect();
        if snapshots == 0 && bytes == 0 && streams == 0 && events.iter().all(|value| *value == 0) {
            return None;
        }
        sessions.sort_unstable_by(|(left_id, left), (right_id, right)| {
            right.cmp(left).then_with(|| left_id.cmp(right_id))
        });
        let top_sessions = sessions
            .into_iter()
            .take(8)
            .map(|(id, count)| format!("{id}:{count}"))
            .collect::<Vec<_>>()
            .join(",");
        let [forwarded, suppressed, remote_suppressed, unchanged, delta, whole, shortcut, throttled, discontinuous, full, mirror, peer_replay, whole_replay, mirror_miss] =
            events;
        Some(format!(
            "daemon.perf window_ms={window_ms} legacy_attach_snapshot={snapshots}/{bytes} legacy_attach_stream={streams} legacy_status_forwarded={forwarded} legacy_status_suppressed={suppressed} remote_event_status_suppressed={remote_suppressed} screen_unchanged={unchanged} screen_delta={delta} screen_whole={whole} screen_whole_shortcut={shortcut} screen_legacy_throttled={throttled} screen_discontinuous={discontinuous} screen_full={full} screen_mirror={mirror} screen_peer_replay={peer_replay} screen_whole_replay={whole_replay} screen_mirror_miss={mirror_miss} top_sessions={top_sessions}\n"
        ))
    }
}

static COUNTERS: LazyLock<Counters> = LazyLock::new(Counters::new);

pub fn note_legacy_attach_snapshot(session_id: &str, bytes: usize) {
    COUNTERS.snapshot(session_id, bytes);
}

pub fn note_legacy_attach_stream(session_id: &str) {
    COUNTERS.stream(session_id);
}

pub fn increment(counter: Counter) {
    COUNTERS.increment(counter);
}

pub fn take_summary_line() -> Option<String> {
    COUNTERS.take_summary_line()
}

/// Attaches the current window counted for `session_id`, without resetting it.
#[cfg(all(any(test, feature = "test-support"), unix))]
pub fn attaches_for_test(session_id: &str) -> u64 {
    COUNTERS
        .window
        .lock()
        .attaches
        .get(session_id)
        .copied()
        .unwrap_or(0)
}

/// The counter's running total, for tests proving a path did or did not execute.
#[cfg(any(test, feature = "test-support"))]
pub fn counter_value(counter: Counter) -> u64 {
    COUNTERS.events[counter as usize].load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Private instances exercise the production formatter without observing or resetting the
    // process-wide counters that screen-cache/legacy-peer tests increment in parallel.
    #[test]
    fn empty_window_writes_nothing() {
        let counters = Counters::new();
        assert_eq!(counters.take_summary_line(), None);
    }

    #[test]
    fn summary_reports_every_counter_and_resets_the_window() {
        let counters = Counters::new();
        counters.snapshot("session-a", 17);
        counters.snapshot("session-a", 23);
        counters.stream("session-b");
        for counter in [
            Counter::LegacyStatusForwarded,
            Counter::LegacyStatusSuppressed,
            Counter::RemoteEventStatusSuppressed,
            Counter::ScreenUnchanged,
            Counter::ScreenDelta,
            Counter::ScreenWhole,
            Counter::ScreenWholeShortcut,
            Counter::ScreenLegacyThrottled,
            Counter::ScreenDiscontinuous,
            Counter::ScreenFull,
            Counter::ScreenMirror,
            Counter::ScreenPeerReplay,
            Counter::ScreenWholeReplay,
            Counter::ScreenMirrorMiss,
        ] {
            counters.increment(counter);
        }
        let line = counters.take_summary_line().expect("nonempty window");
        let (_, fields) = line
            .trim_end()
            .split_once(" legacy_attach_snapshot=")
            .unwrap();
        assert!(line.starts_with("daemon.perf window_ms="));
        assert_eq!(fields, "2/40 legacy_attach_stream=1 legacy_status_forwarded=1 legacy_status_suppressed=1 remote_event_status_suppressed=1 screen_unchanged=1 screen_delta=1 screen_whole=1 screen_whole_shortcut=1 screen_legacy_throttled=1 screen_discontinuous=1 screen_full=1 screen_mirror=1 screen_peer_replay=1 screen_whole_replay=1 screen_mirror_miss=1 top_sessions=session-a:2,session-b:1");
        assert_eq!(counters.take_summary_line(), None);
    }

    #[test]
    fn top_sessions_are_limited_sorted_and_cleared_each_window() {
        let counters = Counters::new();
        for count in 1..=10 {
            for _ in 0..count {
                counters.stream(&format!("session-{count}"));
            }
        }
        let line = counters.take_summary_line().unwrap();
        assert!(line.ends_with("top_sessions=session-10:10,session-9:9,session-8:8,session-7:7,session-6:6,session-5:5,session-4:4,session-3:3\n"));
        counters.stream("fresh");
        assert!(counters
            .take_summary_line()
            .unwrap()
            .ends_with("top_sessions=fresh:1\n"));
    }

    #[test]
    fn parallel_increments_are_not_lost() {
        let counters = Counters::new();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..100 {
                        counters.snapshot("parallel", 2);
                        counters.increment(Counter::ScreenDelta);
                    }
                });
            }
        });
        let line = counters.take_summary_line().unwrap();
        assert!(line.contains("legacy_attach_snapshot=800/1600"));
        assert!(line.contains("screen_delta=800 "));
        assert!(line.ends_with("top_sessions=parallel:800\n"));
    }
}
