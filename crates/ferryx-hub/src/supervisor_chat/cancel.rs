//! Active supervisor chat turn cancellation registry and live delta/activity bus.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Notify};

pub use super::ops::SupervisorToolCall;
use super::ops::{ActivityState, ChatEvent};

/// Maximum number of streaming replay frames retained per thread.
pub const MAX_REPLAY_FRAMES_PER_THREAD: usize = 2048;

/// How long an idle thread's streaming replay ring stays retained for reconnecting clients.
pub const STREAM_REPLAY_TTL: Duration = Duration::from_secs(6 * 60);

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

    /// Returns a cloned handle to observe cancellation without re-registering the turn.
    pub(crate) fn handle(&self) -> TurnCancelHandle {
        self.0.clone()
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

    /// Transitions every currently `Running` turn to `Cancelling`, sets its cancellation flag,
    /// and notifies all waiters. Does not mutate `early_stops`. Returns how many turns were
    /// transitioned.
    pub fn cancel_all_active(&self) -> usize {
        let notifies: Vec<Arc<Notify>> = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut to_notify = Vec::new();
            for entry in state.entries.values_mut() {
                if matches!(entry.lifecycle, TurnLifecycle::Running) {
                    entry.lifecycle = TurnLifecycle::Cancelling;
                    entry.flag.store(true, Ordering::SeqCst);
                    to_notify.push(Arc::clone(&entry.notify));
                }
            }
            to_notify
        };
        let count = notifies.len();
        for notify in notifies {
            notify.notify_waiters();
        }
        count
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

/// Cancels every currently running turn on the process-wide registry without mutating
/// `early_stops`. Returns how many turns transitioned to `cancelling`.
pub fn cancel_all_active() -> usize {
    registry().cancel_all_active()
}

/// Lifecycle phase of a thread's active live stream in [`StreamReplayStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamPhase {
    SettingUp {
        request_id: String,
        turn_id: String,
    },
    Streaming {
        stream_id: String,
        request_id: String,
        turn_id: String,
        last_seq: u64,
    },
    Idle,
}

impl StreamPhase {
    fn as_str(&self) -> &'static str {
        match self {
            Self::SettingUp { .. } => "setting_up",
            Self::Streaming { .. } => "streaming",
            Self::Idle => "idle",
        }
    }
}

/// One sequenced event frame retained in [`StreamReplayStore`] for zero-gap resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SequencedFrame {
    pub seq: u64,
    pub event: ChatEvent,
}

/// Answer to `ChatOp::ResumeStream` / `GET /threads/{id}/stream`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeStreamSnapshot {
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub last_seq: u64,
    pub frames: Vec<SequencedFrame>,
    pub gap: bool,
}

struct ThreadStreamBuffer {
    phase: StreamPhase,
    stream_id: Option<String>,
    request_id: Option<String>,
    turn_id: Option<String>,
    last_seq: u64,
    frames: VecDeque<SequencedFrame>,
    updated_at: Instant,
}

/// Per-bot bounded streaming frame ring enabling zero-gap reconnect/resume across desktop, phone,
/// and loopback WebSocket clients.
#[derive(Default)]
pub struct StreamReplayStore {
    threads: Mutex<HashMap<String, ThreadStreamBuffer>>,
}

impl StreamReplayStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn prune_expired_locked(threads: &mut HashMap<String, ThreadStreamBuffer>) {
        threads.retain(|_, buf| {
            !matches!(buf.phase, StreamPhase::Idle) || buf.updated_at.elapsed() < STREAM_REPLAY_TTL
        });
    }

    /// Marks `thread_id` as setting up a new turn stream, resetting the per-thread replay ring
    /// and returning the fresh `stream_id`.
    pub fn begin_setting_up(&self, thread_id: &str, request_id: &str, turn_id: &str) -> String {
        let stream_id = format!("str-{}", uuid::Uuid::new_v4());
        let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked(&mut threads);
        threads.insert(
            thread_id.to_owned(),
            ThreadStreamBuffer {
                phase: StreamPhase::SettingUp {
                    request_id: request_id.to_owned(),
                    turn_id: turn_id.to_owned(),
                },
                stream_id: Some(stream_id.clone()),
                request_id: Some(request_id.to_owned()),
                turn_id: Some(turn_id.to_owned()),
                last_seq: 0,
                frames: VecDeque::new(),
                updated_at: Instant::now(),
            },
        );
        stream_id
    }

    /// Appends one live event frame to `thread_id`'s replay ring, transitioning `SettingUp` to
    /// `Streaming` and enforcing [`MAX_REPLAY_FRAMES_PER_THREAD`]. Returns the frame sequence id.
    pub fn record_event(&self, thread_id: &str, event: ChatEvent) -> u64 {
        let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked(&mut threads);
        let entry = threads
            .entry(thread_id.to_owned())
            .or_insert_with(|| ThreadStreamBuffer {
                phase: StreamPhase::Idle,
                stream_id: Some(format!("str-{}", uuid::Uuid::new_v4())),
                request_id: None,
                turn_id: None,
                last_seq: 0,
                frames: VecDeque::new(),
                updated_at: Instant::now(),
            });
        let seq = entry.last_seq.saturating_add(1);
        entry.last_seq = seq;
        match &mut entry.phase {
            StreamPhase::SettingUp {
                request_id,
                turn_id,
            } => {
                let stream_id = entry
                    .stream_id
                    .clone()
                    .unwrap_or_else(|| format!("str-{}", uuid::Uuid::new_v4()));
                entry.stream_id = Some(stream_id.clone());
                entry.phase = StreamPhase::Streaming {
                    stream_id,
                    request_id: request_id.clone(),
                    turn_id: turn_id.clone(),
                    last_seq: seq,
                };
            }
            StreamPhase::Streaming { last_seq, .. } => {
                *last_seq = seq;
            }
            StreamPhase::Idle => {}
        }
        entry.frames.push_back(SequencedFrame { seq, event });
        while entry.frames.len() > MAX_REPLAY_FRAMES_PER_THREAD {
            entry.frames.pop_front();
        }
        entry.updated_at = Instant::now();
        seq
    }

    /// Persist-Before-Clear: called ONLY after SQLite commits the terminal turn outcome. Records
    /// an optional terminal event frame and transitions the stream phase to `Idle`, keeping frames
    /// available in the ring for [`STREAM_REPLAY_TTL`].
    pub fn finish_after_persist(
        &self,
        thread_id: &str,
        terminal_event: Option<ChatEvent>,
    ) -> Option<u64> {
        let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked(&mut threads);
        let entry = threads
            .entry(thread_id.to_owned())
            .or_insert_with(|| ThreadStreamBuffer {
                phase: StreamPhase::Idle,
                stream_id: None,
                request_id: None,
                turn_id: None,
                last_seq: 0,
                frames: VecDeque::new(),
                updated_at: Instant::now(),
            });
        let seq = terminal_event.map(|event| {
            let next = entry.last_seq.saturating_add(1);
            entry.last_seq = next;
            entry.frames.push_back(SequencedFrame { seq: next, event });
            while entry.frames.len() > MAX_REPLAY_FRAMES_PER_THREAD {
                entry.frames.pop_front();
            }
            next
        });
        entry.phase = StreamPhase::Idle;
        entry.updated_at = Instant::now();
        seq
    }

    /// Returns a snapshot of `thread_id`'s current stream state and every retained frame with
    /// `seq > after_seq` (or all retained frames when `after_seq` is `None`).
    pub fn resume_since(&self, thread_id: &str, after_seq: Option<u64>) -> ResumeStreamSnapshot {
        let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked(&mut threads);
        let Some(entry) = threads.get(thread_id) else {
            return ResumeStreamSnapshot {
                state: StreamPhase::Idle.as_str().to_owned(),
                stream_id: None,
                request_id: None,
                turn_id: None,
                last_seq: 0,
                frames: Vec::new(),
                gap: false,
            };
        };
        let oldest_seq = entry.frames.front().map(|f| f.seq);
        let (gap, frames) = match after_seq {
            Some(after) if after > entry.last_seq => {
                // Client cursor came from an earlier stream with a larger sequence number.
                (true, entry.frames.iter().cloned().collect())
            }
            Some(after) => {
                let gap = oldest_seq.is_some_and(|oldest| after.saturating_add(1) < oldest);
                let frames = entry
                    .frames
                    .iter()
                    .filter(|f| f.seq > after)
                    .cloned()
                    .collect();
                (gap, frames)
            }
            None => {
                let gap = oldest_seq.is_some_and(|oldest| oldest > 1);
                let frames = entry.frames.iter().cloned().collect();
                (gap, frames)
            }
        };
        ResumeStreamSnapshot {
            state: entry.phase.as_str().to_owned(),
            stream_id: entry.stream_id.clone(),
            request_id: entry.request_id.clone(),
            turn_id: entry.turn_id.clone(),
            last_seq: entry.last_seq,
            frames,
            gap,
        }
    }
}

static STREAM_REPLAY: crate::running_bot::BotSlot<Arc<StreamReplayStore>> =
    crate::running_bot::BotSlot::new();

/// Returns the active bot's [`StreamReplayStore`].
pub fn stream_replay_store() -> Arc<StreamReplayStore> {
    STREAM_REPLAY.with(|store| Arc::clone(store))
}

/// Resumes `thread_id`'s live frame ring from the active bot's [`StreamReplayStore`].
pub fn resume_stream(thread_id: &str, after_seq: Option<u64>) -> ResumeStreamSnapshot {
    stream_replay_store().resume_since(thread_id, after_seq)
}

static LIVE_BUS: OnceLock<broadcast::Sender<ChatEvent>> = OnceLock::new();

/// Broadcast channel for high-frequency live [`ChatEvent::TurnDelta`],
/// [`ChatEvent::ActivityChanged`], and [`ChatEvent::ToolCallUpdated`] updates without mutating
/// frozen `ChatStreamEvent`.
pub fn live_bus() -> &'static broadcast::Sender<ChatEvent> {
    LIVE_BUS.get_or_init(|| {
        let (tx, _rx) = broadcast::channel(512);
        tx
    })
}

/// Publishes one streaming text delta onto [`live_bus`] and records it into [`StreamReplayStore`].
pub fn emit_turn_delta(
    thread_id: impl Into<String>,
    turn_id: impl Into<String>,
    request_id: impl Into<String>,
    delta: impl Into<String>,
    seq: u64,
) {
    let thread_id = thread_id.into();
    let event = ChatEvent::TurnDelta {
        thread_id: thread_id.clone(),
        turn_id: turn_id.into(),
        request_id: request_id.into(),
        delta: delta.into(),
        seq,
    };
    stream_replay_store().record_event(&thread_id, event.clone());
    let _ = live_bus().send(event);
}

/// Publishes one live activity state transition onto [`live_bus`] and records it into
/// [`StreamReplayStore`].
pub fn emit_activity_changed(
    thread_id: impl Into<String>,
    turn_id: impl Into<String>,
    state: ActivityState,
    label: Option<String>,
) {
    let thread_id = thread_id.into();
    let event = ChatEvent::ActivityChanged {
        thread_id: thread_id.clone(),
        turn_id: turn_id.into(),
        state,
        label,
    };
    stream_replay_store().record_event(&thread_id, event.clone());
    let _ = live_bus().send(event);
}

/// Publishes one live tool-call lifecycle update onto [`live_bus`] and records it into
/// [`StreamReplayStore`].
#[allow(clippy::too_many_arguments)]
pub fn emit_tool_call_updated(
    thread_id: impl Into<String>,
    turn_id: impl Into<String>,
    request_id: impl Into<String>,
    call_id: impl Into<String>,
    name: impl Into<String>,
    status: impl Into<String>,
    summary: Option<String>,
    ok: Option<bool>,
    seq: u64,
) {
    let thread_id = thread_id.into();
    let event = ChatEvent::ToolCallUpdated {
        thread_id: thread_id.clone(),
        turn_id: turn_id.into(),
        request_id: request_id.into(),
        call_id: call_id.into(),
        name: name.into(),
        status: status.into(),
        summary,
        ok,
        seq,
    };
    stream_replay_store().record_event(&thread_id, event.clone());
    let _ = live_bus().send(event);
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

    #[tokio::test]
    async fn cancel_all_active_cancels_running_entries_only_and_keeps_early_stops() {
        let reg = TurnCancellationRegistry::new();
        let h1 = reg.register("thr-1", "req-1");
        let h2 = reg.register("thr-2", "req-2");
        let h3 = reg.register("thr-3", "req-done");
        h3.mark_completed();
        let early = reg.cancel_turn("thr-4", "req-early");
        assert!(early.cancelled);

        let count = reg.cancel_all_active();
        assert_eq!(count, 2);
        assert!(h1.is_cancelled());
        assert!(h2.is_cancelled());
        assert!(!h3.is_cancelled());
        // Calling again cancels nothing further.
        assert_eq!(reg.cancel_all_active(), 0);
        // Early stop is still intact for when req-early registers.
        assert!(reg.register("thr-4", "req-early").is_cancelled());
    }

    #[test]
    fn stream_replay_store_tracks_phases_resumes_and_flags_ring_gaps() {
        let store = StreamReplayStore::new();
        let idle = store.resume_since("thr-x", None);
        assert_eq!(idle.state, "idle");
        assert!(idle.frames.is_empty());
        assert!(!idle.gap);

        let stream_id = store.begin_setting_up("thr-x", "req-1", "turn-a");
        let setting = store.resume_since("thr-x", None);
        assert_eq!(setting.state, "setting_up");
        assert_eq!(setting.stream_id.as_deref(), Some(stream_id.as_str()));
        assert_eq!(setting.request_id.as_deref(), Some("req-1"));
        assert_eq!(setting.turn_id.as_deref(), Some("turn-a"));

        let s1 = store.record_event(
            "thr-x",
            ChatEvent::TurnDelta {
                thread_id: "thr-x".into(),
                turn_id: "turn-a".into(),
                request_id: "req-1".into(),
                delta: "hel".into(),
                seq: 1,
            },
        );
        let s2 = store.record_event(
            "thr-x",
            ChatEvent::ToolCallUpdated {
                thread_id: "thr-x".into(),
                turn_id: "turn-a".into(),
                request_id: "req-1".into(),
                call_id: "call-1".into(),
                name: "bash".into(),
                status: "running".into(),
                summary: Some("ls".into()),
                ok: None,
                seq: 2,
            },
        );
        assert_eq!((s1, s2), (1, 2));

        let resumed = store.resume_since("thr-x", Some(1));
        assert_eq!(resumed.state, "streaming");
        assert!(!resumed.gap);
        assert_eq!(resumed.last_seq, 2);
        assert_eq!(resumed.frames.len(), 1);
        assert_eq!(resumed.frames[0].seq, 2);

        store.finish_after_persist(
            "thr-x",
            Some(ChatEvent::TurnCancelled {
                thread_id: "thr-x".into(),
                parent_thread_id: None,
                turn_id: Some("turn-u".into()),
                assistant_turn_id: Some("turn-a".into()),
                request_id: Some("req-1".into()),
                partial_content: Some("hel".into()),
                created_at: "2026-12-25T00:00:00Z".into(),
            }),
        );
        let done = store.resume_since("thr-x", Some(1));
        assert_eq!(done.state, "idle");
        assert_eq!(done.last_seq, 3);
        assert_eq!(done.frames.len(), 2);

        // Overflowing MAX_REPLAY_FRAMES_PER_THREAD marks gap = true for stale cursors.
        store.begin_setting_up("thr-cap", "req-cap", "turn-cap");
        for i in 0..(MAX_REPLAY_FRAMES_PER_THREAD + 10) {
            store.record_event(
                "thr-cap",
                ChatEvent::TurnDelta {
                    thread_id: "thr-cap".into(),
                    turn_id: "turn-cap".into(),
                    request_id: "req-cap".into(),
                    delta: format!("d{i}"),
                    seq: (i + 1) as u64,
                },
            );
        }
        let gapped = store.resume_since("thr-cap", Some(1));
        assert!(gapped.gap);
        assert_eq!(gapped.frames.len(), MAX_REPLAY_FRAMES_PER_THREAD);
        let tail = store.resume_since("thr-cap", Some((MAX_REPLAY_FRAMES_PER_THREAD + 8) as u64));
        assert!(!tail.gap);
        assert_eq!(tail.frames.len(), 2);
    }
}
