//! Helper-owned DAG subscription streaming.
//!
//! Change detection is owned by the helper process: every subscription on one
//! journal directory (keyed by its canonical path) shares one watcher. The
//! watcher sleeps on filesystem change notifications (`notify`), scans the
//! directory only when one arrives, compares full checkpoint *content* hashes
//! (so a rewrite that preserves mtime is still an update), and hands each
//! change to every subscription on that directory. A full content-hash sweep
//! runs every 5 minutes as a safety net; where notifications are unavailable
//! the watcher polls once a second instead. Consumers block in `dag.next` and
//! are woken by that watcher, so the desktop never drives a periodic RPC poll
//! and never resends its known-run set: dedup state lives here, per
//! subscription.
//!
//! Subscriptions are strictly independent of PTY sessions. A watcher thread
//! never reads or mutates `Runtime::sessions`, never owns a PTY, and its exit
//! has no effect on any running child process.
use notify::{
    event::{AccessKind, AccessMode},
    EventKind, RecursiveMode, Watcher,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Condvar, Mutex, Weak,
    },
    time::{Duration, Instant},
};

use super::dag_journal::parse_run_checkpoint;

/// Maximum concurrently open subscriptions across the whole helper runtime.
pub const MAX_SUBSCRIPTIONS: usize = 16;
/// Maximum coalesced pending checkpoint files before the subscription resyncs.
pub const MAX_PENDING_FILES: usize = 64;
/// Maximum `dropped` reports carried by one frame; the rest stay pending.
pub const MAX_DROPPED_PER_FRAME: usize = 16;
/// Payload budget for one delivered frame batch (512 KiB).
/// Note: caller wrappers (such as `dag.subscribe` in helper which stamps `projectId`)
/// fit well within the 1 MiB wire limit.
pub const MAX_BATCH_BYTES: usize = 512 * 1024;
/// Raw checkpoint file size limit at input boundary (e.g. bridge max 1 MiB).
/// Checkpoints exceeding this are refused immediately before reading into memory.
pub const MAX_INPUT_FILE_BYTES: u64 = 1024 * 1024;
/// Maximum allowed serialized size of a single projected snapshot (512 KiB).
/// Projected snapshots exceeding this budget are explicitly reported in dropped.
pub const MAX_PROJECTED_SNAPSHOT_BYTES: usize = 512 * 1024;
/// Per-checkpoint limit retained for backward compatibility / tests.
pub const MAX_SNAPSHOT_BYTES: u64 = MAX_INPUT_FILE_BYTES;
/// Upper bound on a consumer's blocking wait.
pub const MAX_WAIT_MS: u64 = 10_000;
/// A subscription with no consumer call within this window releases itself.
/// This is the backstop for a consumer that dies while parked in `dag.next`:
/// connection EOF is only observed once the blocked call returns (at most
/// `MAX_WAIT_MS` later), and this TTL covers any consumer that stops calling
/// without closing its connection at all.
pub const IDLE_TTL: Duration = Duration::from_secs(60);
/// Full content-hash sweep interval while change notifications cover the
/// directory. A notification already names the file it is about, so this is
/// only a safety net for a change the platform failed to report.
const SAFETY_SWEEP_INTERVAL: Duration = Duration::from_secs(300);
/// Rescan interval while no notifications cover the directory: `notify` could
/// not start, the watch could not be added, or the directory is absent.
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Full content-hash sweep interval while polling. Between sweeps a poll only
/// probes a checkpoint whose (len, mtime, inode) changed.
const POLL_SWEEP_INTERVAL: Duration = Duration::from_secs(5);
/// The watcher thread only stats, reads and hashes files.
const WATCH_THREAD_STACK: usize = 256 * 1024;

type Stamp = (u64, Option<std::time::SystemTime>, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let inode = 0;
    Some((meta.len(), meta.modified().ok(), inode))
}

/// Connection id used by callers that are not bound to a live connection
/// (in-process tests); such subscriptions are released only by explicit
/// `dag.unsubscribe`.
pub const DETACHED_CONNECTION: u64 = 0;

struct State {
    known: HashMap<String, u64>,
    pending: BTreeSet<String>,
    resync: bool,
    /// Last filename enumerated by an in-progress resync. A resync larger than
    /// `MAX_PENDING_FILES` continues from here instead of enumerating the whole
    /// directory into memory at once.
    resync_cursor: Option<String>,
    sequence: u64,
    closed: bool,
    waiters: usize,
    last_activity: std::time::Instant,
}

/// Called after any change a parked `dag.next` may be waiting for, so the helper's event loop
/// re-checks its parked requests. In-process callers without an event loop pass a no-op.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

struct Subscription {
    /// Canonical runs directory; also the key of the watcher it shares.
    runs_dir: PathBuf,
    owner: u64,
    state: Mutex<State>,
    signal: Condvar,
    wake: Wake,
}

impl Subscription {
    /// Wakes both kinds of consumer: a thread blocked in `next` and a request parked on the
    /// event loop.
    fn changed(&self) {
        self.signal.notify_all();
        (self.wake)();
    }
}

/// Lock order: `subscriptions`, then `watchers`, then a watcher's
/// `subscribers`, then a subscription's `state`.
struct Shared {
    subscriptions: Mutex<HashMap<String, Arc<Subscription>>>,
    watchers: Mutex<HashMap<PathBuf, Arc<DirWatch>>>,
}

pub struct DagStreams {
    shared: Arc<Shared>,
    wake: Wake,
    idle_ttl: Duration,
}

/// A consumer waiting for the next frame of one subscription without holding a thread. It
/// counts as a waiter for the idle TTL for as long as it lives.
pub struct DagWait {
    id: String,
    subscription: Arc<Subscription>,
}

impl DagWait {
    /// True once `next` would return without waiting.
    pub fn ready(&self) -> bool {
        self.subscription
            .state
            .lock()
            .map(|s| !s.pending.is_empty() || s.resync || s.closed)
            .unwrap_or(true)
    }
}

impl Drop for DagWait {
    fn drop(&mut self) {
        if let Ok(mut state) = self.subscription.state.lock() {
            state.waiters -= 1;
            state.last_activity = std::time::Instant::now();
        }
    }
}

struct Probe {
    hash: u64,
    len: u64,
    content: Option<Vec<u8>>,
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn project_checkpoint(bytes: &[u8]) -> Result<(Value, usize), String> {
    let raw_str = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    let snapshot = parse_run_checkpoint(raw_str).map_err(|e| e.to_string())?;
    let value = serde_json::to_value(&snapshot).map_err(|e| e.to_string())?;
    let serialized_len = serde_json::to_vec(&value).map_err(|e| e.to_string())?.len();
    Ok((value, serialized_len))
}

fn build_frame(
    id: &str,
    sequence: u64,
    runs: &[Value],
    dropped: &[Value],
    resync: bool,
    more: bool,
) -> Value {
    json!({
        "subscriptionId": id,
        "sequence": sequence,
        "runs": runs,
        "dropped": dropped,
        "resync": resync,
        "more": more,
        "closed": false,
    })
}

#[inline]
fn incremental_addition(item_bytes: usize, existing_count: usize) -> usize {
    item_bytes + usize::from(existing_count > 0)
}

#[inline]
fn json_byte_len(value: &Value) -> usize {
    serde_json::to_vec(value)
        .map(|b| b.len())
        .unwrap_or(MAX_BATCH_BYTES)
}

// Content hashing (not mtime) is what makes a same-timestamp rewrite visible.
// Oversized files are never read into memory; their identity is derived from
// length and mtime so they are reported once instead of on every scan.
fn probe(path: &Path) -> Option<Probe> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len();
    if len > MAX_INPUT_FILE_BYTES {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mut seed = len.to_be_bytes().to_vec();
        seed.extend_from_slice(&mtime.to_be_bytes());
        return Some(Probe {
            hash: fnv1a(&seed),
            len,
            content: None,
        });
    }
    let content = std::fs::read(path).ok()?;
    Some(Probe {
        hash: fnv1a(&content),
        len,
        content: Some(content),
    })
}

fn is_checkpoint(path: &Path) -> bool {
    path.is_file() && path.extension().is_some_and(|ext| ext == "json")
}

impl DagStreams {
    pub fn new() -> Self {
        Self::with_wake(Arc::new(|| {}))
    }

    pub fn with_wake(wake: Wake) -> Self {
        Self::with_idle_ttl(wake, IDLE_TTL)
    }

    fn with_idle_ttl(wake: Wake, idle_ttl: Duration) -> Self {
        Self {
            shared: Arc::new(Shared {
                subscriptions: Mutex::new(HashMap::new()),
                watchers: Mutex::new(HashMap::new()),
            }),
            wake,
            idle_ttl,
        }
    }

    fn get(&self, id: &str) -> Result<Arc<Subscription>, String> {
        self.shared
            .subscriptions
            .lock()
            .map_err(|e| e.to_string())?
            .get(id)
            .cloned()
            .ok_or_else(|| "NOT_FOUND".to_string())
    }

    /// Opens a subscription on `runs_dir` and returns the first frame, which
    /// carries the current inventory (bounded; `more` signals a continuation).
    pub fn subscribe(&self, runs_dir: PathBuf, owner: u64) -> Result<Value, String> {
        // Every spelling of one directory shares its watcher. A directory that does
        // not exist yet keeps the path it was given.
        let runs_dir = std::fs::canonicalize(&runs_dir).unwrap_or(runs_dir);
        let id = uuid::Uuid::new_v4().to_string();
        let subscription = Arc::new(Subscription {
            runs_dir,
            owner,
            state: Mutex::new(State {
                known: HashMap::new(),
                pending: BTreeSet::new(),
                // Seeded as a resync so the first frame is a full inventory.
                resync: true,
                resync_cursor: None,
                sequence: 0,
                closed: false,
                waiters: 0,
                last_activity: std::time::Instant::now(),
            }),
            signal: Condvar::new(),
            wake: self.wake.clone(),
        });

        {
            let mut subscriptions = self
                .shared
                .subscriptions
                .lock()
                .map_err(|e| e.to_string())?;
            // Reap anything the watcher closed on its own (idle TTL) so an
            // abandoned subscription never consumes a slot.
            subscriptions.retain(|_, s| !s.state.lock().map(|st| st.closed).unwrap_or(true));
            if subscriptions.len() >= MAX_SUBSCRIPTIONS {
                return Err("RESOURCE_EXHAUSTED: dag subscription limit reached".into());
            }
            subscriptions.insert(id.clone(), subscription.clone());
        }

        // Attached before the first frame reads the directory, so a change made
        // after that read is always reported.
        if let Err(error) = attach(&self.shared, &subscription, self.idle_ttl) {
            if let Ok(mut subscriptions) = self.shared.subscriptions.lock() {
                subscriptions.remove(&id);
            }
            return Err(error);
        }

        deliver(&subscription, &id)
    }

    /// Blocks until the helper's watcher reports a change, the wait elapses, or
    /// the subscription is released.
    pub fn next(&self, id: &str, wait_ms: u64) -> Result<Value, String> {
        let wait = self.begin_wait(id)?;
        {
            let state = wait.subscription.state.lock().map_err(|e| e.to_string())?;
            drop(
                wait.subscription
                    .signal
                    .wait_timeout_while(state, Self::wait_bound(wait_ms), |s| {
                        s.pending.is_empty() && !s.resync && !s.closed
                    })
                    .map_err(|e| e.to_string())?,
            );
        }
        self.finish_wait(wait)
    }

    /// The longest a `dag.next` may wait, whoever does the waiting.
    pub fn wait_bound(wait_ms: u64) -> Duration {
        Duration::from_millis(wait_ms.min(MAX_WAIT_MS))
    }

    /// Registers a consumer of `id`; pair with [`Self::finish_wait`] once [`DagWait::ready`]
    /// holds or the wait elapsed.
    pub fn begin_wait(&self, id: &str) -> Result<DagWait, String> {
        let subscription = self.get(id)?;
        {
            let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
            state.waiters += 1;
            state.last_activity = std::time::Instant::now();
        }
        subscription.changed();
        Ok(DagWait {
            id: id.to_string(),
            subscription,
        })
    }

    /// Answers a wait: the terminal frame of a closed subscription, else the next frame.
    pub fn finish_wait(&self, wait: DagWait) -> Result<Value, String> {
        let id = wait.id.clone();
        let subscription = wait.subscription.clone();
        drop(wait);
        let state = subscription.state.lock().map_err(|e| e.to_string())?;
        if state.closed {
            let sequence = state.sequence;
            drop(state);
            // Terminal frame: the id is retired, so the next call is
            // NOT_FOUND rather than an endless closed-frame loop.
            if let Ok(mut subscriptions) = self.shared.subscriptions.lock() {
                subscriptions.remove(&id);
            }
            return Ok(json!({
                "subscriptionId": id,
                "sequence": sequence,
                "runs": [],
                "dropped": [],
                "resync": false,
                "more": false,
                "closed": true,
            }));
        }
        drop(state);
        deliver(&subscription, &id)
    }

    pub fn unsubscribe(&self, id: &str) -> Result<Value, String> {
        let removed = {
            let mut subscriptions = self
                .shared
                .subscriptions
                .lock()
                .map_err(|e| e.to_string())?;
            subscriptions
                .retain(|key, s| key == id || !s.state.lock().map(|st| st.closed).unwrap_or(true));
            subscriptions.remove(id)
        };
        let subscription = removed.ok_or_else(|| "NOT_FOUND".to_string())?;
        close(&self.shared, &subscription);
        Ok(json!({ "subscriptionId": id, "closed": true }))
    }

    /// Releases every subscription owned by a connection that went away.
    pub fn close_connection(&self, owner: u64) {
        if owner == DETACHED_CONNECTION {
            return;
        }
        let mut closing = Vec::new();
        if let Ok(mut subscriptions) = self.shared.subscriptions.lock() {
            subscriptions.retain(|_, subscription| {
                if subscription.owner == owner {
                    closing.push(subscription.clone());
                    false
                } else {
                    true
                }
            });
        }
        for subscription in closing {
            close(&self.shared, &subscription);
        }
    }

    #[cfg(test)]
    pub fn subscription_count(&self) -> usize {
        self.shared
            .subscriptions
            .lock()
            .map(|s| s.len())
            .unwrap_or(0)
    }

    /// Directory watchers currently running; one per watched runs directory.
    #[cfg(test)]
    pub fn watcher_count(&self) -> usize {
        self.shared.watchers.lock().map(|w| w.len()).unwrap_or(0)
    }

    /// Whether `id`'s directory is covered by change notifications rather than
    /// the polling fallback.
    #[cfg(test)]
    pub fn notifications_active(&self, id: &str) -> bool {
        let Ok(subscription) = self.get(id) else {
            return false;
        };
        let watchers = self.shared.watchers.lock().expect("dag watchers poisoned");
        watchers
            .get(&subscription.runs_dir)
            .is_some_and(|watch| watch.notifying.load(Ordering::SeqCst))
    }

    /// Test-only: reproduces the watcher/delivery overlap deterministically by
    /// re-enqueuing a name that delivery has already recorded.
    #[cfg(test)]
    pub fn force_pending(&self, id: &str, name: &str) -> bool {
        let Ok(subscription) = self.get(id) else {
            return false;
        };
        let Ok(mut state) = subscription.state.lock() else {
            return false;
        };
        state.pending.insert(name.to_string());
        drop(state);
        subscription.changed();
        true
    }

    /// Test-only: blocks until a consumer is parked inside `next` for `id`.
    /// Event-driven (condvar), never a sleep.
    #[cfg(test)]
    pub fn wait_until_waiting(&self, id: &str, timeout: Duration) -> bool {
        let Ok(subscription) = self.get(id) else {
            return false;
        };
        let state = subscription.state.lock().expect("dag state mutex poisoned");
        let (state, _) = subscription
            .signal
            .wait_timeout_while(state, timeout, |s| s.waiters == 0)
            .expect("dag state mutex poisoned");
        state.waiters > 0
    }
}

#[cfg(test)]
#[path = "dag_stream_tests.rs"]
mod dag_stream_tests;

impl Default for DagStreams {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DagStreams {
    fn drop(&mut self) {
        if let Ok(mut watchers) = self.shared.watchers.lock() {
            for (_, watch) in watchers.drain() {
                watch.stop();
            }
        }
    }
}

/// Adds `subscription` to the watcher of its directory, starting one if none runs.
fn attach(
    shared: &Arc<Shared>,
    subscription: &Arc<Subscription>,
    idle_ttl: Duration,
) -> Result<(), String> {
    let mut watchers = shared.watchers.lock().map_err(|e| e.to_string())?;
    if let Some(watch) = watchers.get(&subscription.runs_dir) {
        watch
            .subscribers
            .lock()
            .map_err(|e| e.to_string())?
            .push(subscription.clone());
        return Ok(());
    }
    let watch = DirWatch::start(subscription.clone(), Arc::downgrade(shared), idle_ttl)?;
    watchers.insert(subscription.runs_dir.clone(), watch);
    Ok(())
}

/// Removes `subscription` from its directory's watcher and stops the watcher
/// once nothing subscribes to that directory.
fn detach(shared: &Shared, subscription: &Arc<Subscription>) {
    let Ok(mut watchers) = shared.watchers.lock() else {
        return;
    };
    let Some(watch) = watchers.get(&subscription.runs_dir).cloned() else {
        return;
    };
    let empty = match watch.subscribers.lock() {
        Ok(mut subscribers) => {
            subscribers.retain(|s| !Arc::ptr_eq(s, subscription));
            subscribers.is_empty()
        }
        Err(_) => true,
    };
    if empty {
        watchers.remove(&subscription.runs_dir);
        watch.stop();
    }
}

fn close(shared: &Shared, subscription: &Arc<Subscription>) {
    detach(shared, subscription);
    if let Ok(mut state) = subscription.state.lock() {
        state.closed = true;
    }
    subscription.changed();
}

fn deliver(subscription: &Arc<Subscription>, id: &str) -> Result<Value, String> {
    let mut resync = false;
    {
        let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
        if state.resync {
            resync = true;
            state.resync = false;
            if state.resync_cursor.is_none() {
                // First pass of a fresh resync: drop all derived state.
                state.pending.clear();
                state.known.clear();
            }

            // Enumerate in filename order and bounded, continuing from the
            // cursor. A directory larger than one batch keeps `resync` set so
            // the caller drains it across frames instead of materializing the
            // whole listing.
            let mut names: Vec<String> = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&subscription.runs_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if !is_checkpoint(&path) {
                        continue;
                    }
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        if state
                            .resync_cursor
                            .as_deref()
                            .is_none_or(|cursor| name > cursor)
                        {
                            names.push(name.to_string());
                        }
                    }
                }
            }
            names.sort();
            let truncated = names.len() > MAX_PENDING_FILES;
            names.truncate(MAX_PENDING_FILES);
            if let Some(last) = names.last().cloned() {
                state.resync_cursor = Some(last);
            }
            for name in names {
                state.pending.insert(name);
            }
            if truncated {
                state.resync = true;
            } else {
                state.resync_cursor = None;
            }
        }
    }

    let mut runs: Vec<Value> = Vec::new();
    let mut dropped: Vec<Value> = Vec::new();
    let base_seq = subscription
        .state
        .lock()
        .map_err(|e| e.to_string())?
        .sequence
        + 1;
    // Track exact JSON byte size incrementally from the empty-frame envelope
    // ("more":false is 1 byte longer than "more":true, so this bounds both).
    let mut frame_bytes = json_byte_len(&build_frame(id, base_seq, &[], &[], resync, false));

    loop {
        let name = {
            let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
            match state.pending.iter().next().cloned() {
                Some(name) => {
                    state.pending.remove(&name);
                    name
                }
                None => break,
            }
        };

        let path = subscription.runs_dir.join(&name);
        let Some(probed) = probe(&path) else {
            // Vanished or unreadable: no tombstone protocol exists, so simply
            // forget it; a recreated file hashes as new.
            let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
            state.known.remove(&name);
            continue;
        };

        {
            // The watcher may re-enqueue a name in the window between this loop
            // popping it and recording its hash. Re-check against `known` after
            // probing so an unchanged checkpoint is never emitted twice in one
            // frame (or across frames).
            let state = subscription.state.lock().map_err(|e| e.to_string())?;
            if state.known.get(&name) == Some(&probed.hash) {
                continue;
            }
        }

        let Some(content) = probed.content else {
            if dropped.len() >= MAX_DROPPED_PER_FRAME {
                let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
                state.pending.insert(name);
                break;
            }
            let drop_entry = json!({
                "file": name,
                "error": "SNAPSHOT_TOO_LARGE",
                "bytes": probed.len,
            });
            let added = incremental_addition(json_byte_len(&drop_entry), dropped.len());
            if frame_bytes + added > MAX_BATCH_BYTES && (!runs.is_empty() || !dropped.is_empty()) {
                let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
                state.pending.insert(name);
                break;
            }
            frame_bytes += added;
            dropped.push(drop_entry);
            let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
            state.known.insert(name, probed.hash);
            continue;
        };

        match project_checkpoint(&content) {
            Ok((projected_val, projected_bytes)) => {
                if projected_bytes > MAX_PROJECTED_SNAPSHOT_BYTES {
                    if dropped.len() >= MAX_DROPPED_PER_FRAME {
                        let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
                        state.pending.insert(name);
                        break;
                    }
                    let drop_entry = json!({
                        "file": name.clone(),
                        "error": "SNAPSHOT_TOO_LARGE",
                        "bytes": projected_bytes as u64,
                    });
                    let added = incremental_addition(json_byte_len(&drop_entry), dropped.len());
                    if frame_bytes + added > MAX_BATCH_BYTES
                        && (!runs.is_empty() || !dropped.is_empty())
                    {
                        let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
                        state.pending.insert(name);
                        break;
                    }
                    frame_bytes += added;
                    dropped.push(drop_entry);
                    let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
                    state.known.insert(name, probed.hash);
                    continue;
                }

                let added = incremental_addition(projected_bytes, runs.len());
                if frame_bytes + added > MAX_BATCH_BYTES {
                    if !runs.is_empty() || !dropped.is_empty() {
                        // Batched: defer to subsequent frame so current frame stays within 512KiB
                        let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
                        state.pending.insert(name);
                        break;
                    }
                    // Single run alone exceeds frame budget (with envelope wrapper) -> report drop
                    if dropped.len() >= MAX_DROPPED_PER_FRAME {
                        let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
                        state.pending.insert(name);
                        break;
                    }
                    let drop_entry = json!({
                        "file": name.clone(),
                        "error": "SNAPSHOT_TOO_LARGE",
                        "bytes": projected_bytes as u64,
                    });
                    frame_bytes += incremental_addition(json_byte_len(&drop_entry), dropped.len());
                    dropped.push(drop_entry);
                    let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
                    state.known.insert(name, probed.hash);
                    continue;
                }

                frame_bytes += added;
                runs.push(projected_val);
            }
            Err(error) => {
                if dropped.len() >= MAX_DROPPED_PER_FRAME {
                    let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
                    state.pending.insert(name);
                    break;
                }
                let drop_entry = json!({
                    "file": name.clone(),
                    "error": "INVALID_CHECKPOINT_JSON",
                    "bytes": probed.len,
                    "detail": error,
                });
                let added = incremental_addition(json_byte_len(&drop_entry), dropped.len());
                if frame_bytes + added > MAX_BATCH_BYTES
                    && (!runs.is_empty() || !dropped.is_empty())
                {
                    let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
                    state.pending.insert(name);
                    break;
                }
                frame_bytes += added;
                dropped.push(drop_entry);
            }
        }
        let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
        state.known.insert(name, probed.hash);
    }

    let frame = {
        let mut state = subscription.state.lock().map_err(|e| e.to_string())?;
        state.sequence += 1;
        state.last_activity = std::time::Instant::now();
        let more = !state.pending.is_empty() || state.resync;
        build_frame(id, state.sequence, &runs, &dropped, resync, more)
    };
    debug_assert!(
        serde_json::to_vec(&frame).is_ok_and(|b| b.len() <= MAX_BATCH_BYTES)
            || (runs.is_empty() && dropped.len() <= 1),
        "incremental dag_stream frame size exceeded MAX_BATCH_BYTES"
    );
    Ok(frame)
}

enum WatchMsg {
    Fs(notify::Result<notify::Event>),
    Stop,
}

/// One watcher per runs directory, shared by every subscription on it.
struct DirWatch {
    subscribers: Mutex<Vec<Arc<Subscription>>>,
    stopped: AtomicBool,
    /// Whether change notifications currently cover the directory (else it polls).
    notifying: AtomicBool,
    control: mpsc::Sender<WatchMsg>,
}

impl DirWatch {
    fn start(
        first: Arc<Subscription>,
        shared: Weak<Shared>,
        idle_ttl: Duration,
    ) -> Result<Arc<Self>, String> {
        let (control, events) = mpsc::channel();
        let notices = control.clone();
        // Platforms or filesystems without change notifications fall back to polling.
        let notifier = notify::recommended_watcher(move |event| {
            let _ = notices.send(WatchMsg::Fs(event));
        })
        .ok();
        // The watch is added here, before the first frame reads the directory.
        let scanner = Scanner::new(first.runs_dir.clone(), notifier);
        let watch = Arc::new(DirWatch {
            subscribers: Mutex::new(vec![first]),
            stopped: AtomicBool::new(false),
            notifying: AtomicBool::new(scanner.watching),
            control,
        });
        let runner = watch.clone();
        std::thread::Builder::new()
            .name("ferryx-dag-watch".into())
            .stack_size(WATCH_THREAD_STACK)
            .spawn(move || runner.run(scanner, events, shared, idle_ttl))
            .map_err(|e| format!("RESOURCE_EXHAUSTED: dag watcher: {e}"))?;
        Ok(watch)
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let _ = self.control.send(WatchMsg::Stop);
    }

    fn subscribers(&self) -> Vec<Arc<Subscription>> {
        self.subscribers
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    fn run(
        self: Arc<Self>,
        mut scanner: Scanner,
        events: mpsc::Receiver<WatchMsg>,
        shared: Weak<Shared>,
        idle_ttl: Duration,
    ) {
        // The opening subscription's first frame may predate the watch: start with a
        // full sweep so nothing changed in between is missed.
        let mut batch = Batch {
            touched: true,
            full: true,
            ..Batch::default()
        };
        loop {
            if self.stopped.load(Ordering::SeqCst) {
                return;
            }
            self.expire_idle(&shared, idle_ttl);
            if self.stopped.load(Ordering::SeqCst) {
                return;
            }
            if batch.root_gone {
                // The directory the watch was added to went away. A recreated one is
                // normally a new identity, replaced below; one that reused the old
                // identity gets the watch re-added and a full sweep for what it missed.
                // The event may also be a late one about an instance already replaced,
                // so it never forces a resync on its own.
                scanner.rewatch_same_instance();
                batch.full = true;
            }
            if batch.touched || scanner.sweep_due() {
                match scanner.refresh_presence() {
                    Presence::Absent => {}
                    Presence::Same => {
                        let full = batch.full || scanner.sweep_due();
                        let observed = scanner.scan(full, &batch.named);
                        self.distribute(observed, false);
                    }
                    Presence::Fresh { replaced } => {
                        // A replaced directory leaves every subscriber's known set
                        // stale: resync them. A directory seen for the first time is
                        // just new files.
                        let observed = scanner.scan(true, &HashSet::new());
                        self.distribute(observed, replaced);
                    }
                }
                self.notifying.store(scanner.watching, Ordering::SeqCst);
                batch = Batch::default();
            }

            let timeout = self
                .next_deadline(&scanner, idle_ttl)
                .saturating_duration_since(Instant::now());
            match events.recv_timeout(timeout) {
                Ok(message) => {
                    batch.absorb(message, &scanner.runs_dir);
                    // Coalesce a burst (write, close, rename) into one scan.
                    while let Ok(message) = events.try_recv() {
                        batch.absorb(message, &scanner.runs_dir);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !scanner.watching {
                        batch.touched = true;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// The earliest of the next sweep, the next poll and the next idle-TTL expiry.
    fn next_deadline(&self, scanner: &Scanner, idle_ttl: Duration) -> Instant {
        let now = Instant::now();
        let mut deadline = scanner.last_sweep + scanner.sweep_interval();
        if !scanner.watching {
            deadline = deadline.min(now + POLL_INTERVAL);
        }
        for subscription in self.subscribers() {
            let Ok(state) = subscription.state.lock() else {
                continue;
            };
            if state.closed {
                continue;
            }
            // A parked consumer keeps the subscription alive; its TTL restarts when it
            // returns, so re-check one TTL from now.
            let idle_since = if state.waiters > 0 {
                now
            } else {
                state.last_activity
            };
            deadline = deadline.min(idle_since + idle_ttl);
        }
        deadline
    }

    /// Releases every subscription nobody has used for `idle_ttl`.
    fn expire_idle(&self, shared: &Weak<Shared>, idle_ttl: Duration) {
        for subscription in self.subscribers() {
            let expired = match subscription.state.lock() {
                Ok(mut state)
                    if !state.closed
                        && state.waiters == 0
                        && state.last_activity.elapsed() >= idle_ttl =>
                {
                    state.closed = true;
                    true
                }
                _ => false,
            };
            if !expired {
                continue;
            }
            // Abandoned subscription: remove it from the registry rather than leaking
            // it until another call, then wake anything still holding it.
            if let Some(shared) = shared.upgrade() {
                if let Ok(mut subscriptions) = shared.subscriptions.lock() {
                    subscriptions.retain(|_, current| !Arc::ptr_eq(current, &subscription));
                }
                detach(&shared, &subscription);
            }
            subscription.changed();
        }
    }

    /// Hands one scan's results to every subscription on the directory.
    fn distribute(&self, observed: Vec<(String, u64)>, resync: bool) {
        if observed.is_empty() && !resync {
            return;
        }
        for subscription in self.subscribers() {
            let Ok(mut state) = subscription.state.lock() else {
                continue;
            };
            if state.closed {
                continue;
            }
            let mut changed = false;
            if resync {
                state.pending.clear();
                state.resync = true;
                state.resync_cursor = None;
                changed = true;
            } else {
                for (name, hash) in &observed {
                    if state.known.get(name) == Some(hash) || state.pending.contains(name) {
                        continue;
                    }
                    if state.pending.len() >= MAX_PENDING_FILES {
                        // Bounded queue: collapse to a resync instead of growing.
                        state.pending.clear();
                        state.resync = true;
                        state.resync_cursor = None;
                        changed = true;
                        break;
                    }
                    state.pending.insert(name.clone());
                    changed = true;
                }
            }
            drop(state);
            if changed {
                subscription.changed();
            }
        }
    }
}

/// Notifications received since the last scan.
#[derive(Default)]
struct Batch {
    touched: bool,
    full: bool,
    /// The watched directory itself was removed or renamed.
    root_gone: bool,
    /// File names a notification reported; probed even if their stamp is unchanged.
    named: HashSet<String>,
}

impl Batch {
    fn absorb(&mut self, message: WatchMsg, runs_dir: &Path) {
        match message {
            WatchMsg::Stop => {}
            WatchMsg::Fs(Err(_)) => {
                self.touched = true;
                self.full = true;
            }
            WatchMsg::Fs(Ok(event)) => {
                if event.need_rescan() {
                    self.touched = true;
                    self.full = true;
                    return;
                }
                // Reads (including this watcher's own) are not changes.
                if let EventKind::Access(kind) = event.kind {
                    if kind != AccessKind::Close(AccessMode::Write) {
                        return;
                    }
                }
                self.touched = true;
                let root_event = matches!(
                    event.kind,
                    EventKind::Remove(_) | EventKind::Modify(notify::event::ModifyKind::Name(_))
                );
                for path in event.paths {
                    if root_event && path == runs_dir {
                        self.root_gone = true;
                    }
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        self.named.insert(name.to_string());
                    }
                }
            }
        }
    }
}

/// Identity of one instance of a directory, so a deleted and recreated
/// directory is told apart from the original.
#[derive(Clone, Copy, PartialEq, Eq)]
struct DirIdentity {
    inode: u64,
    created: Option<std::time::SystemTime>,
}

fn dir_identity(path: &Path) -> Option<DirIdentity> {
    let meta = std::fs::metadata(path).ok().filter(|m| m.is_dir())?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let inode = 0;
    Some(DirIdentity {
        inode,
        created: meta.created().ok(),
    })
}

enum Presence {
    Absent,
    Same,
    Fresh { replaced: bool },
}

struct Scanner {
    runs_dir: PathBuf,
    notifier: Option<notify::RecommendedWatcher>,
    /// Whether change notifications currently cover the directory.
    watching: bool,
    /// The directory instance being watched; `None` while it is absent.
    identity: Option<DirIdentity>,
    /// Whether any instance of the directory has been seen.
    seen: bool,
    stamps: HashMap<String, Stamp>,
    last_sweep: Instant,
}

impl Scanner {
    fn new(runs_dir: PathBuf, notifier: Option<notify::RecommendedWatcher>) -> Self {
        let mut scanner = Self {
            runs_dir,
            notifier,
            watching: false,
            identity: None,
            seen: false,
            stamps: HashMap::new(),
            last_sweep: Instant::now(),
        };
        scanner.identity = dir_identity(&scanner.runs_dir);
        scanner.seen = scanner.identity.is_some();
        if scanner.seen {
            scanner.watch();
        }
        scanner
    }

    fn watch(&mut self) {
        self.watching = self.notifier.as_mut().is_some_and(|notifier| {
            notifier
                .watch(&self.runs_dir, RecursiveMode::NonRecursive)
                .is_ok()
        });
    }

    fn rewatch_same_instance(&mut self) {
        if self.identity.is_none() || dir_identity(&self.runs_dir) != self.identity {
            return;
        }
        if let Some(notifier) = self.notifier.as_mut() {
            let _ = notifier.unwatch(&self.runs_dir);
        }
        self.watch();
    }

    fn sweep_interval(&self) -> Duration {
        if self.watching {
            SAFETY_SWEEP_INTERVAL
        } else {
            POLL_SWEEP_INTERVAL
        }
    }

    fn sweep_due(&self) -> bool {
        self.last_sweep.elapsed() >= self.sweep_interval()
    }

    /// Notices a deleted, created or replaced directory and moves the watch to the
    /// instance that exists now.
    fn refresh_presence(&mut self) -> Presence {
        let current = dir_identity(&self.runs_dir);
        if current == self.identity {
            if current.is_none() {
                // Nothing to sweep while absent; the poll keeps checking.
                self.last_sweep = Instant::now();
                return Presence::Absent;
            }
            return Presence::Same;
        }
        if let Some(notifier) = self.notifier.as_mut() {
            let _ = notifier.unwatch(&self.runs_dir);
        }
        self.watching = false;
        self.stamps.clear();
        self.identity = current;
        if current.is_none() {
            self.last_sweep = Instant::now();
            return Presence::Absent;
        }
        let replaced = self.seen;
        self.seen = true;
        self.watch();
        Presence::Fresh { replaced }
    }

    /// Returns the content hash of every checkpoint that may have changed: all of
    /// them on a `full` sweep, else those whose stamp moved or that a notification
    /// named.
    fn scan(&mut self, full: bool, named: &HashSet<String>) -> Vec<(String, u64)> {
        if full {
            self.last_sweep = Instant::now();
        }
        let mut seen: HashMap<String, Stamp> = HashMap::new();
        let mut observed: Vec<(String, u64)> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&self.runs_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !is_checkpoint(&path) {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()).map(String::from) else {
                    continue;
                };
                let current = stamp(&path);
                if !full && !named.contains(&name) {
                    if let Some(unchanged) = current.filter(|c| self.stamps.get(&name) == Some(c)) {
                        seen.insert(name, unchanged);
                        continue;
                    }
                }
                if let Some(probed) = probe(&path) {
                    // Stamp only what was actually probed, so an unreadable file
                    // is retried on the next scan rather than at the next sweep.
                    if let Some(current) = current {
                        seen.insert(name.clone(), current);
                    }
                    observed.push((name, probed.hash));
                }
            }
        }
        self.stamps = seen;
        observed
    }
}

#[cfg(test)]
mod budget_and_ttl_tests {
    use super::*;

    #[test]
    fn incremental_frame_size_matches_exact_serialized_length() {
        let id = "sub-123";
        let seq = 42;
        let mut runs = Vec::new();
        let mut dropped = Vec::new();
        let mut tracked = json_byte_len(&build_frame(id, seq, &[], &[], false, false));

        for i in 0..5 {
            let run = json!({ "runId": format!("r-{i}"), "status": "running" });
            tracked += incremental_addition(json_byte_len(&run), runs.len());
            runs.push(run);
            assert_eq!(
                tracked,
                json_byte_len(&build_frame(id, seq, &runs, &dropped, false, false))
            );
        }
        for i in 0..3 {
            let drop =
                json!({ "file": format!("bad-{i}.json"), "error": "INVALID_CHECKPOINT_JSON" });
            tracked += incremental_addition(json_byte_len(&drop), dropped.len());
            dropped.push(drop);
            assert_eq!(
                tracked,
                json_byte_len(&build_frame(id, seq, &runs, &dropped, false, false))
            );
        }
    }

    #[test]
    fn watcher_removes_expired_subscription_from_registry_on_idle_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let tx = Mutex::new(tx);
        let streams = DagStreams::with_idle_ttl(
            Arc::new(move || {
                let _ = tx.lock().unwrap().send(());
            }),
            Duration::from_millis(200),
        );
        streams
            .subscribe(dir.path().to_path_buf(), DETACHED_CONNECTION)
            .unwrap();
        assert_eq!(streams.subscription_count(), 1);
        assert_eq!(streams.watcher_count(), 1);

        // Every release wakes the consumer side, so each check follows an event.
        let deadline = Instant::now() + Duration::from_secs(10);
        while streams.subscription_count() > 0 || streams.watcher_count() > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                rx.recv_timeout(left).is_ok(),
                "expired subscription must be removed from the registry and its watcher stopped"
            );
        }
    }
}
