//! Active supervisor chat turn cancellation registry and live delta/activity bus.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Notify};

use super::ops::{ActivityState, ChatEvent};

/// Maximum number of finished (`completed` / `cancelled`) entries retained for idempotent
/// `cancel_turn` lookups before the oldest finished entries are evicted.
pub const MAX_FINISHED_ENTRIES: usize = 1024;

/// How long, and how many, stops of turns that have not registered yet are kept: a send is still
/// being forwarded or its attachments decoded when its stop arrives.
const EARLY_STOP_TTL: Duration = Duration::from_secs(120);
const MAX_EARLY_STOPS: usize = 256;

/// Result of attempting to cancel an in-flight supervisor chat turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelTurnResult {
    pub cancelled: bool,
    pub status: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnLifecycle {
    Running,
    Cancelling,
    Cancelled,
    Completed,
}

impl TurnLifecycle {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Cancelling => "cancelling",
            Self::Cancelled => "cancelled",
            Self::Completed => "completed",
        }
    }
}

struct TurnEntry {
    lifecycle: TurnLifecycle,
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

#[derive(Default)]
struct RegistryState {
    entries: HashMap<(String, String), TurnEntry>,
    finished_order: VecDeque<(String, String)>,
    /// Stops that arrived before their turn, oldest first.
    early_stops: VecDeque<((String, String), Instant)>,
}

fn expire_early_stops_locked(state: &mut RegistryState) {
    while state
        .early_stops
        .front()
        .is_some_and(|(_, at)| at.elapsed() >= EARLY_STOP_TTL)
        || state.early_stops.len() > MAX_EARLY_STOPS
    {
        state.early_stops.pop_front();
    }
}

fn evict_finished_locked(state: &mut RegistryState) {
    while state.finished_order.len() > MAX_FINISHED_ENTRIES {
        let Some(oldest) = state.finished_order.pop_front() else {
            break;
        };
        let is_finished = state.entries.get(&oldest).is_some_and(|e| {
            matches!(
                e.lifecycle,
                TurnLifecycle::Completed | TurnLifecycle::Cancelled
            )
        });
        if is_finished {
            state.entries.remove(&oldest);
        }
    }
}

/// Handle held by the executing turn to observe cancellation and mark completion.
#[derive(Clone)]
pub struct TurnCancelHandle {
    thread_id: String,
    request_id: String,
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
    registry: Arc<Mutex<RegistryState>>,
}

impl TurnCancelHandle {
    /// Returns true once a caller has requested cancellation for this turn.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Resolves once cancellation is requested for this turn.
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }

    /// Marks the turn as finished: `completed` unless cancellation was requested, in which case
    /// it transitions to `cancelled`.
    pub fn mark_completed(&self) {
        let key = (self.thread_id.clone(), self.request_id.clone());
        let mut state = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        let transitioned = if let Some(entry) = state.entries.get_mut(&key) {
            if matches!(entry.lifecycle, TurnLifecycle::Cancelling) {
                entry.lifecycle = TurnLifecycle::Cancelled;
                true
            } else if matches!(entry.lifecycle, TurnLifecycle::Running) {
                entry.lifecycle = TurnLifecycle::Completed;
                true
            } else {
                false
            }
        } else {
            false
        };
        if transitioned {
            state.finished_order.push_back(key);
            evict_finished_locked(&mut state);
        }
    }

    /// Explicitly marks the turn as cancelled and wakes any waiters.
    pub fn mark_cancelled(&self) {
        let key = (self.thread_id.clone(), self.request_id.clone());
        self.flag.store(true, Ordering::SeqCst);
        let mut state = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        let transitioned = if let Some(entry) = state.entries.get_mut(&key) {
            let was_active = matches!(
                entry.lifecycle,
                TurnLifecycle::Running | TurnLifecycle::Cancelling
            );
            entry.lifecycle = TurnLifecycle::Cancelled;
            was_active
        } else {
            false
        };
        if transitioned {
            state.finished_order.push_back(key);
            evict_finished_locked(&mut state);
        }
        drop(state);
        self.notify.notify_waiters();
    }
}

/// A turn registered on the process-wide registry for as long as it runs: dropping it, on any
/// path out of the turn (a refusal, an error, a panic), marks the turn finished.
pub(crate) struct RunningTurn(TurnCancelHandle);

impl RunningTurn {
    pub(crate) fn enter(thread_id: &str, request_id: &str) -> Self {
        Self(registry().register(thread_id, request_id))
    }

    /// Resolves once the owner stopped this turn.
    pub(crate) async fn stopped(&self) {
        self.0.cancelled().await;
    }
}

impl Drop for RunningTurn {
    fn drop(&mut self) {
        self.0.mark_completed();
    }
}

/// Thread-safe in-memory registry tracking active and recently finished turns by
/// `(thread_id, request_id)`.
#[derive(Clone, Default)]
pub struct TurnCancellationRegistry {
    inner: Arc<Mutex<RegistryState>>,
}

impl TurnCancellationRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an in-flight turn and returns a handle for observing cancellation.
    pub fn register(&self, thread_id: &str, request_id: &str) -> TurnCancelHandle {
        let flag = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(Notify::new());
        let key = (thread_id.to_owned(), request_id.to_owned());
        let mut entry = TurnEntry {
            lifecycle: TurnLifecycle::Running,
            flag: Arc::clone(&flag),
            notify: Arc::clone(&notify),
        };
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        expire_early_stops_locked(&mut state);
        if let Some(index) = state
            .early_stops
            .iter()
            .position(|(stopped, _)| *stopped == key)
        {
            state.early_stops.remove(index);
            entry.lifecycle = TurnLifecycle::Cancelling;
            flag.store(true, Ordering::SeqCst);
        }
        state.entries.insert(key, entry);
        evict_finished_locked(&mut state);
        drop(state);
        TurnCancelHandle {
            thread_id: thread_id.to_owned(),
            request_id: request_id.to_owned(),
            flag,
            notify,
            registry: Arc::clone(&self.inner),
        }
    }

    /// Marks an active turn as completed without dropping its status entry so subsequent
    /// idempotent `cancel_turn` calls report `completed` rather than `not_running`.
    pub fn mark_completed(&self, thread_id: &str, request_id: &str) {
        let key = (thread_id.to_owned(), request_id.to_owned());
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let transitioned = if let Some(entry) = state.entries.get_mut(&key) {
            if matches!(entry.lifecycle, TurnLifecycle::Cancelling) {
                entry.lifecycle = TurnLifecycle::Cancelled;
                true
            } else if matches!(entry.lifecycle, TurnLifecycle::Running) {
                entry.lifecycle = TurnLifecycle::Completed;
                true
            } else {
                false
            }
        } else {
            false
        };
        if transitioned {
            state.finished_order.push_back(key);
            evict_finished_locked(&mut state);
        }
    }

    /// Idempotently requests cancellation for `(thread_id, request_id)`.
    ///
    /// - Running -> transitions to `cancelling`, wakes waiters, returns `{ cancelled: true, status: "cancelling" }`.
    /// - A turn not registered yet is stopped when it registers within [`EARLY_STOP_TTL`]: the first
    ///   call answers as for a running turn.
    /// - Repeated calls or calls after completion return `{ cancelled: false, status: ... }` without error.
    pub fn cancel_turn(&self, thread_id: &str, request_id: &str) -> CancelTurnResult {
        let key = (thread_id.to_owned(), request_id.to_owned());
        let notify = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            expire_early_stops_locked(&mut state);
            let Some(entry) = state.entries.get_mut(&key) else {
                let first = !state.early_stops.iter().any(|(stopped, _)| *stopped == key);
                if first {
                    state.early_stops.push_back((key, Instant::now()));
                    expire_early_stops_locked(&mut state);
                }
                return CancelTurnResult {
                    cancelled: first,
                    status: TurnLifecycle::Cancelling.as_str().to_owned(),
                };
            };
            match entry.lifecycle {
                TurnLifecycle::Running => {
                    entry.lifecycle = TurnLifecycle::Cancelling;
                    entry.flag.store(true, Ordering::SeqCst);
                    Arc::clone(&entry.notify)
                }
                other => {
                    return CancelTurnResult {
                        cancelled: false,
                        status: other.as_str().to_owned(),
                    };
                }
            }
        };
        notify.notify_waiters();
        CancelTurnResult {
            cancelled: true,
            status: TurnLifecycle::Cancelling.as_str().to_owned(),
        }
    }

    /// Removes a turn entry from the registry (for cleanup/tests).
    pub fn remove(&self, thread_id: &str, request_id: &str) {
        let key = (thread_id.to_owned(), request_id.to_owned());
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .remove(&key);
    }
}

static REGISTRY: OnceLock<TurnCancellationRegistry> = OnceLock::new();

/// Returns the process-wide supervisor chat turn cancellation registry.
pub fn registry() -> &'static TurnCancellationRegistry {
    REGISTRY.get_or_init(TurnCancellationRegistry::new)
}

/// Idempotently cancels an in-flight turn on the process-wide registry.
pub fn cancel_turn(thread_id: &str, request_id: &str) -> CancelTurnResult {
    registry().cancel_turn(thread_id, request_id)
}

static LIVE_BUS: OnceLock<broadcast::Sender<ChatEvent>> = OnceLock::new();

/// Broadcast channel for high-frequency live [`ChatEvent::TurnDelta`] and
/// [`ChatEvent::ActivityChanged`] updates without mutating frozen `ChatStreamEvent`.
pub fn live_bus() -> &'static broadcast::Sender<ChatEvent> {
    LIVE_BUS.get_or_init(|| {
        let (tx, _rx) = broadcast::channel(512);
        tx
    })
}

/// Publishes one streaming text delta onto [`live_bus`].
pub fn emit_turn_delta(
    thread_id: impl Into<String>,
    turn_id: impl Into<String>,
    request_id: impl Into<String>,
    delta: impl Into<String>,
    seq: u64,
) {
    let _ = live_bus().send(ChatEvent::TurnDelta {
        thread_id: thread_id.into(),
        turn_id: turn_id.into(),
        request_id: request_id.into(),
        delta: delta.into(),
        seq,
    });
}

/// Publishes one live activity state transition onto [`live_bus`].
pub fn emit_activity_changed(
    thread_id: impl Into<String>,
    turn_id: impl Into<String>,
    state: ActivityState,
    label: Option<String>,
) {
    let _ = live_bus().send(ChatEvent::ActivityChanged {
        thread_id: thread_id.into(),
        turn_id: turn_id.into(),
        state,
        label,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_that_precedes_its_turn_stops_it_when_it_registers() {
        let reg = TurnCancellationRegistry::new();
        let first = reg.cancel_turn("thr-1", "req-early");
        assert_eq!(
            (first.cancelled, first.status.as_str()),
            (true, "cancelling")
        );
        let again = reg.cancel_turn("thr-1", "req-early");
        assert_eq!(
            (again.cancelled, again.status.as_str()),
            (false, "cancelling")
        );

        assert!(!reg.register("thr-1", "req-other").is_cancelled());
        assert!(reg.register("thr-1", "req-early").is_cancelled());
        reg.mark_completed("thr-1", "req-early");
        assert_eq!(reg.cancel_turn("thr-1", "req-early").status, "cancelled");
    }

    #[test]
    fn cancel_running_turn_is_idempotent_across_repeats_and_completion() {
        let reg = TurnCancellationRegistry::new();
        let handle = reg.register("thr-1", "req-1");
        assert!(!handle.is_cancelled());

        let first = reg.cancel_turn("thr-1", "req-1");
        assert_eq!(
            first,
            CancelTurnResult {
                cancelled: true,
                status: "cancelling".to_owned(),
            }
        );
        assert!(handle.is_cancelled());

        let second = reg.cancel_turn("thr-1", "req-1");
        assert_eq!(
            second,
            CancelTurnResult {
                cancelled: false,
                status: "cancelling".to_owned(),
            }
        );

        handle.mark_completed();
        let after_finish = reg.cancel_turn("thr-1", "req-1");
        assert_eq!(
            after_finish,
            CancelTurnResult {
                cancelled: false,
                status: "cancelled".to_owned(),
            }
        );
    }

    #[test]
    fn cancel_after_normal_completion_returns_completed_without_error() {
        let reg = TurnCancellationRegistry::new();
        let handle = reg.register("thr-2", "req-2");
        handle.mark_completed();

        assert_eq!(
            reg.cancel_turn("thr-2", "req-2"),
            CancelTurnResult {
                cancelled: false,
                status: "completed".to_owned(),
            }
        );
        assert!(!handle.is_cancelled());
    }

    #[tokio::test]
    async fn concurrent_cancel_calls_elect_exactly_one_winner() {
        let reg = Arc::new(TurnCancellationRegistry::new());
        let handle = reg.register("thr-race", "req-race");

        let mut tasks = Vec::new();
        for _ in 0..16 {
            let reg = Arc::clone(&reg);
            tasks.push(tokio::spawn(async move {
                reg.cancel_turn("thr-race", "req-race")
            }));
        }

        let mut results = Vec::new();
        for task in tasks {
            results.push(task.await.expect("cancel task joined"));
        }

        let winners = results.iter().filter(|r| r.cancelled).count();
        assert_eq!(winners, 1, "exactly one concurrent cancel may win");
        assert!(
            results.iter().all(|r| r.status == "cancelling"),
            "all concurrent callers observe cancelling state"
        );

        handle.cancelled().await;
        assert!(handle.is_cancelled());
    }

    #[test]
    fn live_bus_emits_turn_delta_and_activity_changed() {
        let mut rx = live_bus().subscribe();
        emit_turn_delta("thr-live", "turn-1", "req-1", "hello ", 1);
        emit_activity_changed(
            "thr-live",
            "turn-1",
            ActivityState::RunningTool,
            Some("bash".to_owned()),
        );

        let mut seen_delta = false;
        let mut seen_activity = false;
        while let Ok(event) = rx.try_recv() {
            match event {
                ChatEvent::TurnDelta {
                    thread_id,
                    delta,
                    seq,
                    ..
                } if thread_id == "thr-live" && delta == "hello " && seq == 1 => {
                    seen_delta = true;
                }
                ChatEvent::ActivityChanged {
                    thread_id,
                    state: ActivityState::RunningTool,
                    label,
                    ..
                } if thread_id == "thr-live" && label.as_deref() == Some("bash") => {
                    seen_activity = true;
                }
                _ => {}
            }
        }
        assert!(seen_delta);
        assert!(seen_activity);
    }

    #[test]
    fn evicts_oldest_finished_entries_when_over_cap() {
        let reg = TurnCancellationRegistry::new();
        for i in 0..(MAX_FINISHED_ENTRIES + 50) {
            let req = format!("req-{i}");
            let handle = reg.register("thr-evict", &req);
            handle.mark_completed();
        }
        let state = reg.inner.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(state.entries.len(), MAX_FINISHED_ENTRIES);
        assert!(!state
            .entries
            .contains_key(&("thr-evict".to_owned(), "req-0".to_owned())));
        assert!(state.entries.contains_key(&(
            "thr-evict".to_owned(),
            format!("req-{}", MAX_FINISHED_ENTRIES + 49)
        )));
    }
}
