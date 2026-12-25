use crate::ipc::{run_blocking, IpcError, IpcErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SwitchDebugEntry {
    pub run_id: String,
    pub sequence: u64,
    pub event: String,
    pub wall_time_ms: f64,
    #[serde(default)]
    pub details: Value,
}

pub const MAX_CONCURRENT_SINK_TASKS: usize = 16;
pub const MAX_ENTRY_BYTES: usize = 4096;
pub const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;

static DEBUG_SINK_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static DEBUG_SINK_DROPS: AtomicU64 = AtomicU64::new(0);
/// Open append handles plus bytes written, keyed by log path. Holding the lock also serializes
/// rotation. Tracking the size in memory avoids a `metadata` call per entry.
static SINK_FILES: Mutex<Option<HashMap<std::path::PathBuf, (std::fs::File, u64)>>> =
    Mutex::new(None);

static NATIVE_DEBUG_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static NATIVE_DEBUG_RUN_ID: Mutex<Option<String>> = Mutex::new(None);

type ScopedSinkFn = Arc<dyn Fn(&SwitchDebugEntry) + Send + Sync>;
static SCOPED_SINK_REGISTRY: Mutex<Option<HashMap<String, (u64, ScopedSinkFn)>>> = Mutex::new(None);
static SCOPED_SINK_TOKEN_GEN: AtomicU64 = AtomicU64::new(1);

pub fn set_scoped_sink_for_operation<F>(operation_id: &str, sink: F) -> impl Drop
where
    F: Fn(&SwitchDebugEntry) + Send + Sync + 'static,
{
    let token = SCOPED_SINK_TOKEN_GEN.fetch_add(1, Ordering::Relaxed);
    let mut guard = SCOPED_SINK_REGISTRY
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    map.insert(operation_id.to_string(), (token, Arc::new(sink)));

    struct ScopedOpSinkGuard {
        key: String,
        token: u64,
    }
    impl Drop for ScopedOpSinkGuard {
        fn drop(&mut self) {
            let mut guard = SCOPED_SINK_REGISTRY
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(map) = guard.as_mut() {
                if let Some((existing_token, _)) = map.get(&self.key) {
                    if *existing_token == self.token {
                        map.remove(&self.key);
                    }
                }
            }
        }
    }
    ScopedOpSinkGuard {
        key: operation_id.to_string(),
        token,
    }
}

pub fn native_debug_run_id() -> String {
    let mut guard = NATIVE_DEBUG_RUN_ID
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if let Some(id) = guard.as_ref() {
        id.clone()
    } else {
        let id = format!("native-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        *guard = Some(id.clone());
        id
    }
}

pub fn debug_sink_drop_count() -> u64 {
    DEBUG_SINK_DROPS.load(Ordering::Relaxed)
}

pub fn debug_sink_in_flight() -> usize {
    DEBUG_SINK_IN_FLIGHT.load(Ordering::Relaxed)
}

/// Serializes tests that reset or exhaust the global sink slots, so they cannot starve or
/// underflow each other's [`SinkTaskGuard`]s.
#[cfg(test)]
static SINK_METRICS_TEST_LOCK: Mutex<()> = Mutex::new(());

pub fn reset_debug_sink_metrics_for_test() {
    DEBUG_SINK_IN_FLIGHT.store(0, Ordering::SeqCst);
    DEBUG_SINK_DROPS.store(0, Ordering::SeqCst);
    NATIVE_DEBUG_SEQUENCE.store(0, Ordering::SeqCst);
}

pub struct SinkTaskGuard;

impl SinkTaskGuard {
    pub fn try_acquire() -> Option<Self> {
        let in_flight = DEBUG_SINK_IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
        if in_flight >= MAX_CONCURRENT_SINK_TASKS {
            DEBUG_SINK_IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
            DEBUG_SINK_DROPS.fetch_add(1, Ordering::Relaxed);
            None
        } else {
            Some(Self)
        }
    }
}

impl Drop for SinkTaskGuard {
    fn drop(&mut self) {
        DEBUG_SINK_IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

pub fn is_release_persisted_event(event: &str) -> bool {
    matches!(
        event,
        "terminal.surface.input.accepted"
            | "terminal.surface.input.dispatch"
            | "terminal.surface.input.stage.backend_write_start"
            | "terminal.surface.input.stage.backend_write"
            | "terminal.surface.input.stage.backend_write_result"
            | "terminal.surface.presentation.receipt"
            | "terminal.surface.presented"
            | "terminal.surface.bounds_acknowledged"
            | "terminal.surface.input.dropped.overflow"
            | "terminal.surface.input.dropped.rate"
            | "terminal.surface.input.dropped.owner_mismatch"
            | "terminal.surface.input.dropped.summary"
            | "terminal.surface.input.in_flight_slow"
            | "terminal.surface.input.error.recovering"
            | "terminal.surface.input.failed"
            | "terminal.surface.input.sent"
            | "terminal.surface.presentation.stale"
    )
}

pub fn switch_debug_sink_enabled(debug_build: bool, env_flag: Option<&str>) -> bool {
    debug_build || env_flag == Some("1")
}

/// The opt-in flag is read once per process: the sink is consulted on every keystroke and every
/// rendered frame, and a `getenv` syscall on that path is pure overhead for a value that cannot
/// change without restarting the app. Tests read the environment directly, so they skip the cache.
#[cfg(not(test))]
static SWITCH_DEBUG_ENV_ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

#[cfg(test)]
fn switch_debug_env_opted_in() -> bool {
    // Unit tests flip `FERRYX_SWITCH_DEBUG` between cases, so they must observe the current
    // environment; a process-wide `OnceLock` would freeze whichever value the first test set.
    std::env::var("FERRYX_SWITCH_DEBUG").ok().as_deref() == Some("1")
}

#[cfg(not(test))]
fn switch_debug_env_opted_in() -> bool {
    *SWITCH_DEBUG_ENV_ENABLED
        .get_or_init(|| std::env::var("FERRYX_SWITCH_DEBUG").ok().as_deref() == Some("1"))
}

fn switch_debug_sink_enabled_here() -> bool {
    cfg!(debug_assertions) || switch_debug_env_opted_in()
}

/// Whether per-keystroke / per-frame events are worth constructing at all. Release builds keep
/// them off unless `FERRYX_SWITCH_DEBUG=1`, so a hot path can skip the `serde_json::json!` tree
/// instead of paying for an event the sink would drop.
#[cfg(test)]
pub fn high_frequency_switch_debug_enabled() -> bool {
    // A `--release` test build must still produce the events its assertions read, so test builds
    // keep full fidelity and only a real release binary takes the skip.
    true
}

/// Whether per-keystroke / per-frame events are worth constructing at all. Release builds keep
/// them off unless `FERRYX_SWITCH_DEBUG=1`, so a hot path can skip the `serde_json::json!` tree
/// instead of paying for an event the sink would drop.
#[cfg(not(test))]
pub fn high_frequency_switch_debug_enabled() -> bool {
    switch_debug_sink_enabled_here()
}

/// Events that fire at keystroke or frame cadence. In a release build one append per event is the
/// dominant disk cost of an idle-or-streaming pane, and none of them is worth that by default.
/// Anomaly-shaped variants (`…stage.slow`, `…stage.stall`, drops, failures) stay rare and keep
/// persisting, so a release build can still explain a stuck pane.
pub fn is_high_frequency_event(event: &str) -> bool {
    if event.starts_with("terminal.surface.input.stage.") {
        // `stage.slow` is the rare "this stage exceeded its budget" anomaly, not a per-keystroke
        // stage transition; it must survive the release gate.
        return !event.ends_with(".slow");
    }
    matches!(
        event,
        "terminal.surface.input.accepted"
            | "terminal.surface.input.dispatch"
            | "terminal.surface.input.sent"
            | "terminal.surface.presented"
            | "terminal.surface.presentation.receipt"
            // The per-chunk render receipt is the one render event that fires at frame cadence.
            // `terminal.render.attach`/`reattach`/`redraw` are rare, user-driven lifecycle events.
            | "terminal.render.vt_consumed"
    )
}

pub fn should_persist_event(event: &str) -> bool {
    should_persist_entry(switch_debug_sink_enabled_here(), event)
}

/// Sink-level gate: the persistence policy above, minus the high-frequency events a release build
/// only keeps when explicitly opted in. Rare lifecycle, error and anomaly events still persist.
#[cfg(test)]
pub fn should_persist_to_disk(event: &str) -> bool {
    // Same reasoning as `high_frequency_switch_debug_enabled`: test builds, including release test
    // runs, must observe every event they assert on.
    should_persist_event(event)
}

/// Sink-level gate: the persistence policy above, minus the high-frequency events a release build
/// only keeps when explicitly opted in. Rare lifecycle, error and anomaly events still persist.
#[cfg(not(test))]
pub fn should_persist_to_disk(event: &str) -> bool {
    should_persist_to_disk_entry(switch_debug_sink_enabled_here(), event)
}

/// [`should_persist_to_disk`] with the build/opt-in decision passed in, so the release gate is
/// testable without depending on how the test binary itself was compiled.
pub fn should_persist_to_disk_entry(enabled: bool, event: &str) -> bool {
    if !enabled && is_high_frequency_event(event) {
        return false;
    }
    should_persist_entry(enabled, event)
}

pub fn should_persist_entry(debug_enabled: bool, event: &str) -> bool {
    debug_enabled || is_release_persisted_event(event)
        || event.starts_with("terminal.surface.input.dropped")
        || event.starts_with("terminal.surface.input.gate")
        || event.starts_with("terminal.surface.input.slow")
        || event.starts_with("terminal.surface.input.in_flight")
        || event.starts_with("terminal.surface.input.backend")
        || event.starts_with("terminal.surface.input.stage")
        || event.starts_with("terminal.surface.input.stall")
        || event.starts_with("app.watchdog")
        // Periodic traffic and long-task summaries: at most one record per kind every 30 s.
        || event.starts_with("app.perf.")
        // Per-chunk render receipts are debug-only: one disk write per output chunk is the
        // dominant idle-and-streaming cost of a release build.
        || (event.starts_with("terminal.render.") && event != "terminal.render.vt_consumed")
        || event.starts_with("terminal.open.")
        || event.starts_with("project.register.")
        || event.starts_with("terminal.surface.attach.")
        || event.starts_with("terminal.surface.bounds.")
        || event.starts_with("terminal.surface.detach.")
        // A drop the native destination received but that produced no paste is otherwise
        // indistinguishable from one macOS never routed at all. Drops are rare, user-driven.
        || event.starts_with("terminal.surface.drop.")
        || event == "terminal.surface.skipped"
        || event == "terminal.surface.cover"
        || is_release_persisted_navigation_event(event)
}

/// Worktree selection, workspace swaps and restores are rare, user-driven transitions. Without
/// them a release build cannot explain a row that opens another project's tabs or a "New
/// Terminal" that produces nothing. `workspace.render` fires on every render and stays debug-only.
pub fn is_release_persisted_navigation_event(event: &str) -> bool {
    event.starts_with("worktree.")
        || (event.starts_with("workspace.") && event != "workspace.render")
}

const SWITCH_DEBUG_FILE: &str = "ferryx-switch-debug.jsonl";
/// Per-chunk render receipts get their own file so their volume cannot rotate the rare
/// lifecycle events out of the main log within minutes.
const SWITCH_DEBUG_RENDER_FILE: &str = "ferryx-switch-debug-render.jsonl";

fn switch_debug_file_for_event(event: &str) -> &'static str {
    if event == "terminal.render.vt_consumed" {
        SWITCH_DEBUG_RENDER_FILE
    } else {
        SWITCH_DEBUG_FILE
    }
}

fn switch_debug_path(root: &std::path::Path, file_name: &str) -> std::path::PathBuf {
    root.join(file_name)
}

pub fn is_allowlisted_detail_key(k: &str) -> bool {
    matches!(
        k,
        "nested"
            | "operationId"
            | "backendSessionId"
            | "localSessionId"
            | "attemptedIncarnation"
            | "attemptedDaemonEpoch"
            | "classification"
            | "errorSource"
            | "reportedSessionId"
            | "reportedDaemonEpoch"
            | "reportedIncarnation"
            | "retryCount"
            | "bannerRetryThreshold"
            | "refreshedIdentityAfterDetach"
            | "sessionId"
            | "paneIdentity"
            | "bindingKey"
            | "attemptGeneration"
            | "daemonEpoch"
            | "vtEpoch"
            | "incarnation"
            | "payloadBytes"
            | "durationMs"
            | "success"
            | "errorCode"
            | "consumedSequence"
            | "cursorCol"
            | "cursorRow"
            | "cellWidthPx"
            | "cellHeightPx"
            | "presented"
            | "renderDeferred"
            | "queuedAt"
            | "dispatchedAt"
            | "startedAt"
            | "wallTimeMs"
            | "sequence"
            | "runId"
            | "event"
            | "reason"
            | "totalDroppedInStall"
            | "dropsSinceLastReport"
            | "consecutiveDrops"
            | "queuedEntries"
            | "queuedBytes"
            | "runningAgeMs"
            | "remoteConnectionState"
            | "total"
            | "recovered"
            | "bounds"
            | "scaleFactor"
            | "x"
            | "y"
            | "width"
            | "height"
            | "generation"
            | "covered"
            | "visible"
            | "surfaceVisible"
            | "interactive"
            | "suspended"
            | "isExited"
            | "totalBytes"
            | "dropReason"
            | "textLength"
            | "commandLength"
            | "clipboardLength"
            | "inputLength"
            | "preeditLength"
            | "keyEventPresent"
            // Workspace / worktree navigation identity, so a release log can say which project
            // and which worktree a selection, swap, registration or terminal open concerned.
            | "workspaceId"
            | "workspaceIds"
            | "persistedWorkspaceIds"
            | "currentWorkspaceId"
            | "ownerWorkspaceId"
            | "requestedWorkspaceId"
            | "registeredWorkspaceId"
            | "mountedWorkspaceId"
            | "fromWorkspaceId"
            | "toWorkspaceId"
            | "incomingStateWorkspaceId"
            | "repoRoot"
            | "worktreePath"
            | "requestedPath"
            | "preferredPath"
            | "activeWorktreePath"
            | "incomingActiveWorktreePath"
            | "listedPaths"
            | "tabId"
            | "activeTabId"
            | "parkedActiveTabId"
            | "tabCount"
            | "activeTabCount"
            | "parkedTabCount"
            | "sessionCount"
            | "worktreeCount"
            | "listedCount"
            | "liveCount"
            | "initialWorktreeCount"
            | "incomingWorktreeCount"
            | "incomingTabCount"
            | "incomingSessionCount"
            | "outgoingTabCount"
            | "outgoingSessionCount"
            | "allowCreate"
            | "pendingCrossProject"
            | "adopted"
            | "cancelled"
            | "current"
            | "stage"
            | "source"
            | "status"
            | "outcome"
            | "code"
            | "registrationAttempt"
            | "recoveredFromHmr"
            | "backendOverride"
            // `app.perf.*` summaries (WebView traffic, frontend long tasks and dispatches).
            | "intervalMs"
            | "emits"
            | "invokes"
            | "dispatches"
            | "name"
            | "count"
            | "bytes"
            | "emitCount"
            | "emitBytes"
            | "invokeCount"
            | "dispatchCount"
            | "longTaskCount"
            | "longTaskTotalMs"
            | "longTaskMaxMs"
            | "truncated"
            | "otherEmitCount"
            | "otherInvokeCount"
            // `app.perf.recovery`: SSH recovery and agent-ack counts per backend session.
            | "sessions"
            | "acks"
            | "attempt"
            | "rearm"
            | "probe"
            | "paused"
            | "resumed"
            | "lastState"
            | "lastFailureKind"
            | "sent"
            | "skipped"
            | "ok"
            | "error"
            | "codes"
    )
}

pub fn normalize_error_code(raw: &str) -> &'static str {
    match raw {
        "TIMEOUT" | "timeout" => "TIMEOUT",
        "SESSION_NOT_FOUND" | "session_not_found" => "SESSION_NOT_FOUND",
        "STALE_GENERATION" | "stale_generation" => "STALE_GENERATION",
        "QUEUE_OVERFLOW" | "queue_overflow" => "QUEUE_OVERFLOW",
        "IO_ERROR" | "io_error" => "IO_ERROR",
        "PERMISSION_DENIED" | "permission_denied" => "PERMISSION_DENIED",
        "DISCONNECTED" | "disconnected" => "DISCONNECTED",
        "ALREADY_EXISTS" | "already_exists" => "ALREADY_EXISTS",
        "INVALID_VALUE" | "invalid_value" => "INVALID_VALUE",
        "INTERNAL_ERROR" | "internal_error" => "INTERNAL_ERROR",
        "BOUNDS_ERROR" | "bounds_error" => "BOUNDS_ERROR",
        "UNKNOWN_BOUNDS_ERROR" => "UNKNOWN_BOUNDS_ERROR",
        "PAIRED_HOST_DISCONNECTED" => "PAIRED_HOST_DISCONNECTED",
        "PAIRED_HOST_INVALID_RESPONSE" => "PAIRED_HOST_INVALID_RESPONSE",
        "PAIRED_PROXY_MISSING" => "PAIRED_PROXY_MISSING",
        _ => "UNKNOWN_ERROR",
    }
}

pub fn sanitize_switch_debug_details(_event: &str, details: &Value) -> Value {
    fn sanitize_value(v: &Value) -> Value {
        match v {
            Value::Object(map) => {
                let mut sanitized = serde_json::Map::new();
                for (k, val) in map {
                    if k == "text"
                        || k == "keyEvent"
                        || k == "clipboard"
                        || k == "input"
                        || k == "command"
                        || k == "preedit"
                    {
                        if let Value::String(s) = val {
                            sanitized.insert(format!("{k}Length"), Value::from(s.len()));
                        } else {
                            sanitized.insert(format!("{k}Present"), Value::from(!val.is_null()));
                        }
                    } else if k == "error" && !val.is_number() {
                        let code = match val {
                            Value::Object(err_obj) => err_obj
                                .get("code")
                                .and_then(Value::as_str)
                                .map(normalize_error_code)
                                .unwrap_or("UNKNOWN_ERROR"),
                            Value::String(err_str) => normalize_error_code(err_str),
                            _ => "UNKNOWN_ERROR",
                        };
                        sanitized.insert("errorCode".to_string(), Value::from(code));
                    } else if is_allowlisted_detail_key(k) {
                        sanitized.insert(k.clone(), sanitize_value(val));
                    }
                }
                Value::Object(sanitized)
            }
            Value::Array(arr) => Value::Array(arr.iter().map(sanitize_value).collect()),
            other => other.clone(),
        }
    }
    sanitize_value(details)
}

pub(crate) fn log_native_switch_debug(entry: Value) {
    let event = entry
        .get("event")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !should_persist_to_disk(&event) {
        return;
    }
    let Some(_guard) = SinkTaskGuard::try_acquire() else {
        return;
    };

    let full_entry = if entry.get("runId").is_some() && entry.get("sequence").is_some() {
        match serde_json::from_value::<SwitchDebugEntry>(entry) {
            Ok(mut e) => {
                e.details = sanitize_switch_debug_details(&e.event, &e.details);
                e
            }
            Err(_) => return,
        }
    } else {
        let details = entry.get("details").cloned().unwrap_or(Value::Null);
        let sanitized_details = sanitize_switch_debug_details(&event, &details);
        let wall_time_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        let seq = NATIVE_DEBUG_SEQUENCE.fetch_add(1, Ordering::SeqCst) + 1;
        SwitchDebugEntry {
            run_id: native_debug_run_id(),
            sequence: seq,
            event,
            wall_time_ms,
            details: sanitized_details,
        }
    };

    let op_key = full_entry
        .details
        .get("operationId")
        .or_else(|| full_entry.details.get("sessionId"))
        .and_then(Value::as_str);

    if let Some(k) = op_key {
        let hook = {
            let guard = SCOPED_SINK_REGISTRY
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard
                .as_ref()
                .and_then(|map| map.get(k).map(|(_, h)| Arc::clone(h)))
        };
        if let Some(hook) = hook {
            hook(&full_entry);
        }
    }

    let persist = move || {
        let _guard = _guard;
        let file_name = switch_debug_file_for_event(&full_entry.event);
        if let Err(error) = append_switch_debug_entry(&std::env::temp_dir(), file_name, &full_entry)
        {
            tracing::warn!(?error, "Could not persist native switch debug entry");
        }
    };
    // Callers include threads outside any Tokio runtime, so the headless build uses a plain
    // thread where the desktop build uses Tauri's runtime-independent blocking pool.
    #[cfg(feature = "desktop")]
    tauri::async_runtime::spawn_blocking(ferryx_foundation::task::boxed_job(persist));
    #[cfg(not(feature = "desktop"))]
    std::thread::spawn(persist);
}

/// Event name of the periodic WebView traffic summary.
pub const WEBVIEW_TRAFFIC_EVENT: &str = "app.perf.webview_traffic";
/// A summary is written once this much time has passed since the window opened, on the next
/// counted call, so an idle app writes nothing.
const TRAFFIC_SUMMARY_INTERVAL_MS: u64 = 30_000;
/// Most names listed per kind; the rest are only in the `other*Count` totals.
const TRAFFIC_SUMMARY_TOP: usize = 32;
/// The sink drops an entry over [`MAX_ENTRY_BYTES`], and 32 + 32 rows with long names serialize
/// past it, so tail rows are folded into the `other*Count` totals until the details fit this
/// budget, which leaves room for the entry envelope.
const TRAFFIC_DETAILS_BUDGET_BYTES: usize = 3_200;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct Traffic {
    count: u64,
    bytes: u64,
}

#[derive(Clone, Copy)]
enum TrafficKind {
    Emit,
    Invoke,
}

/// Events the desktop emitted to its WebView and invoke calls the WebView made, by name, since
/// `started_ms`.
#[derive(Default)]
struct TrafficWindow {
    started_ms: u64,
    emits: HashMap<String, Traffic>,
    invokes: HashMap<String, Traffic>,
}

impl TrafficWindow {
    fn add(&mut self, kind: TrafficKind, name: &str, bytes: u64) {
        let map = match kind {
            TrafficKind::Emit => &mut self.emits,
            TrafficKind::Invoke => &mut self.invokes,
        };
        if let Some(slot) = map.get_mut(name) {
            slot.count += 1;
            slot.bytes += bytes;
            return;
        }
        // The name is copied only the first time it is seen in a window.
        let slot = map.entry(name.to_owned()).or_default();
        slot.count += 1;
        slot.bytes += bytes;
    }

    /// The summary record once the window is at least [`TRAFFIC_SUMMARY_INTERVAL_MS`] old; the
    /// window then restarts at `now_ms`.
    fn take_summary_if_due(&mut self, now_ms: u64) -> Option<Value> {
        let interval_ms = now_ms.saturating_sub(self.started_ms);
        if interval_ms < TRAFFIC_SUMMARY_INTERVAL_MS {
            return None;
        }
        let summary = traffic_summary(interval_ms, &self.emits, &self.invokes);
        self.emits.clear();
        self.invokes.clear();
        self.started_ms = now_ms;
        summary
    }
}

/// The `app.perf.webview_traffic` record, or `None` when nothing was counted.
fn traffic_summary(
    interval_ms: u64,
    emits: &HashMap<String, Traffic>,
    invokes: &HashMap<String, Traffic>,
) -> Option<Value> {
    if emits.is_empty() && invokes.is_empty() {
        return None;
    }
    /// The top rows by count as `(count, row)`, and the summed count of the rows beyond them.
    fn top(map: &HashMap<String, Traffic>, with_bytes: bool) -> (Vec<(u64, Value)>, u64) {
        let mut rows: Vec<(&String, &Traffic)> = map.iter().collect();
        rows.sort_by(|a, b| b.1.count.cmp(&a.1.count).then_with(|| a.0.cmp(b.0)));
        let other = rows
            .iter()
            .skip(TRAFFIC_SUMMARY_TOP)
            .map(|(_, traffic)| traffic.count)
            .sum();
        let listed = rows
            .into_iter()
            .take(TRAFFIC_SUMMARY_TOP)
            .map(|(name, traffic)| {
                let row = if with_bytes {
                    serde_json::json!({ "name": name, "count": traffic.count, "bytes": traffic.bytes })
                } else {
                    serde_json::json!({ "name": name, "count": traffic.count })
                };
                (traffic.count, row)
            })
            .collect();
        (listed, other)
    }
    let (mut top_emits, mut other_emit_count) = top(emits, true);
    let (mut top_invokes, mut other_invoke_count) = top(invokes, false);
    let mut truncated = emits.len() > TRAFFIC_SUMMARY_TOP || invokes.len() > TRAFFIC_SUMMARY_TOP;
    let emit_count = emits.values().map(|t| t.count).sum::<u64>();
    let emit_bytes = emits.values().map(|t| t.bytes).sum::<u64>();
    let invoke_count = invokes.values().map(|t| t.count).sum::<u64>();
    loop {
        let rows = |listed: &[(u64, Value)]| {
            listed
                .iter()
                .map(|(_, row)| row.clone())
                .collect::<Vec<_>>()
        };
        let details = serde_json::json!({
            "intervalMs": interval_ms,
            "emitCount": emit_count,
            "emitBytes": emit_bytes,
            "invokeCount": invoke_count,
            "emits": rows(&top_emits),
            "invokes": rows(&top_invokes),
            "otherEmitCount": other_emit_count,
            "otherInvokeCount": other_invoke_count,
            "truncated": truncated,
        });
        let fits = details.to_string().len() <= TRAFFIC_DETAILS_BUDGET_BYTES;
        if fits || (top_emits.is_empty() && top_invokes.is_empty()) {
            return Some(serde_json::json!({ "event": WEBVIEW_TRAFFIC_EVENT, "details": details }));
        }
        // Drop the lowest-count row of the longer list into its kind's total.
        let (listed, other) = if top_emits.len() >= top_invokes.len() {
            (&mut top_emits, &mut other_emit_count)
        } else {
            (&mut top_invokes, &mut other_invoke_count)
        };
        if let Some((count, _)) = listed.pop() {
            *other += count;
        }
        truncated = true;
    }
}

static TRAFFIC: Mutex<Option<TrafficWindow>> = Mutex::new(None);

fn record_traffic(kind: TrafficKind, name: &str, bytes: u64) {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0);
    let summary = {
        let mut guard = TRAFFIC.lock().unwrap_or_else(|p| p.into_inner());
        let window = guard.get_or_insert_with(|| TrafficWindow {
            started_ms: now_ms,
            ..TrafficWindow::default()
        });
        window.add(kind, name, bytes);
        window.take_summary_if_due(now_ms)
    };
    // Written by the switch-debug sink on a blocking thread, outside the counter lock.
    if let Some(summary) = summary {
        log_native_switch_debug(summary);
    }
}

/// Counts bytes a serializer writes without keeping them.
struct ByteCounter(u64);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len() as u64;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Counts one event emitted to the WebView and its JSON payload size.
pub fn record_webview_emit<S: Serialize + ?Sized>(event: &str, payload: &S) {
    let mut counter = ByteCounter(0);
    let _ = serde_json::to_writer(&mut counter, payload);
    record_traffic(TrafficKind::Emit, event, counter.0);
}

/// Counts one invoke call from the WebView.
pub fn record_webview_invoke(command: &str) {
    record_traffic(TrafficKind::Invoke, command, 0);
}

fn append_switch_debug_entry(
    root: &std::path::Path,
    file_name: &str,
    entry: &impl Serialize,
) -> Result<(), IpcError> {
    use std::fs::OpenOptions;
    use std::io::Write;

    let serialized = serde_json::to_string(entry)
        .map_err(|error| IpcError::internal(format!("serialize switch debug entry: {error}")))?;

    if serialized.len() > MAX_ENTRY_BYTES {
        DEBUG_SINK_DROPS.fetch_add(1, Ordering::Relaxed);
        return Err(IpcError::new(
            IpcErrorCode::PayloadTooLarge,
            format!(
                "Switch debug entry exceeds max size of {MAX_ENTRY_BYTES} bytes (actual: {})",
                serialized.len()
            ),
        ));
    }

    let path = switch_debug_path(root, file_name);
    let mut sink_files = SINK_FILES.lock().unwrap_or_else(|p| p.into_inner());
    let files = sink_files.get_or_insert_with(HashMap::new);

    let open = |path: &std::path::Path| -> Result<(std::fs::File, u64), IpcError> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| IpcError::internal(format!("open switch debug log: {error}")))?;
        let len = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        Ok((file, len))
    };

    if !files.contains_key(&path) {
        let opened = open(&path)?;
        files.insert(path.clone(), opened);
    }
    if files
        .get(&path)
        .is_some_and(|(_, len)| *len >= MAX_LOG_FILE_BYTES)
    {
        files.remove(&path);
        let rotated_path = root.join(format!("{file_name}.1"));
        let _ = std::fs::rename(&path, &rotated_path);
        let opened = open(&path)?;
        files.insert(path.clone(), opened);
    }

    let Some((file, len)) = files.get_mut(&path) else {
        return Err(IpcError::internal("switch debug log handle missing"));
    };
    match writeln!(file, "{serialized}") {
        Ok(()) => {
            *len += serialized.len() as u64 + 1;
            Ok(())
        }
        Err(error) => {
            // Drop the handle so the next entry reopens the log.
            files.remove(&path);
            Err(IpcError::internal(format!(
                "write switch debug log: {error}"
            )))
        }
    }
}

/// Drops every cached sink handle so tests can rewrite or delete log files out of band.
#[cfg(test)]
fn close_cached_switch_debug_files() {
    *SINK_FILES.lock().unwrap_or_else(|p| p.into_inner()) = None;
}

/// Most entries one `cmd_switch_debug_log_batch` call may carry; the webview flushes at this size
/// or once per second, whichever comes first.
pub const MAX_SWITCH_DEBUG_BATCH_ENTRIES: usize = 256;

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_switch_debug_log(entry: SwitchDebugEntry) -> Result<(), IpcError> {
    log_switch_debug_entry(std::env::temp_dir(), entry).await
}

/// Persists a webview batch with the same per-entry processing as [`cmd_switch_debug_log`], in
/// order. A failing entry does not stop the ones after it; the first error is returned.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_switch_debug_log_batch(entries: Vec<SwitchDebugEntry>) -> Result<(), IpcError> {
    log_switch_debug_entries(std::env::temp_dir(), entries).await
}

#[cfg(feature = "desktop")]
async fn log_switch_debug_entries(
    root: std::path::PathBuf,
    entries: Vec<SwitchDebugEntry>,
) -> Result<(), IpcError> {
    if entries.len() > MAX_SWITCH_DEBUG_BATCH_ENTRIES {
        return Err(IpcError::new(
            IpcErrorCode::InvalidRequest,
            format!(
                "Switch debug batch exceeds {MAX_SWITCH_DEBUG_BATCH_ENTRIES} entries (actual: {})",
                entries.len()
            ),
        )
        .with_details(serde_json::json!({
            "maxEntries": MAX_SWITCH_DEBUG_BATCH_ENTRIES,
            "entries": entries.len(),
        })));
    }
    let mut first_error = None;
    for entry in entries {
        if let Err(error) = log_switch_debug_entry(root.clone(), entry).await {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(feature = "desktop")]
async fn log_switch_debug_entry(
    root: std::path::PathBuf,
    mut entry: SwitchDebugEntry,
) -> Result<(), IpcError> {
    if !should_persist_to_disk(&entry.event) {
        return Ok(());
    }
    let Some(guard) = SinkTaskGuard::try_acquire() else {
        return Ok(());
    };
    entry.details = sanitize_switch_debug_details(&entry.event, &entry.details);
    let op_key = entry
        .details
        .get("operationId")
        .or_else(|| entry.details.get("sessionId"))
        .and_then(Value::as_str);

    if let Some(k) = op_key {
        let hook = {
            let guard = SCOPED_SINK_REGISTRY
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard
                .as_ref()
                .and_then(|map| map.get(k).map(|(_, h)| Arc::clone(h)))
        };
        if let Some(hook) = hook {
            hook(&entry);
        }
    }
    run_blocking(move || {
        let _guard = guard;
        let file_name = switch_debug_file_for_event(&entry.event);
        append_switch_debug_entry(&root, file_name, &entry)
    })
    .await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PaneLivenessVerdict {
    Idle,
    BlockedInQueue,
    BlockedInIpcWrite,
    BlockedInReaderPaused,
    BlockedInKernelStopped,
    BlockedInAttributedSuspension,
    BlockedInPresentation,
    UnknownApplicationResponse,
    Unknown,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneLivenessSnapshot {
    pub telemetry_available: bool,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub vt_session_id: Option<String>,
    #[serde(default)]
    pub operation_id: Option<String>,
    #[serde(default)]
    pub stage: Option<String>,
    #[serde(default)]
    pub queued_head_age_ms: Option<u64>,
    #[serde(default)]
    pub queued_count: Option<usize>,
    #[serde(default)]
    pub executing_running_age_ms: Option<u64>,
    #[serde(default)]
    pub write_pending_ms: Option<u64>,
    #[serde(default)]
    pub write_success: Option<bool>,
    #[serde(default)]
    pub reader_paused: Option<bool>,
    #[serde(default)]
    pub kernel_stopped: Option<bool>,
    #[serde(default)]
    pub registry_suspended: Option<bool>,
    #[serde(default)]
    pub suspended: Option<bool>,
    #[serde(default)]
    pub suspension_source: Option<String>,
    #[serde(default)]
    pub verified_actuation_receipt: Option<bool>,
    #[serde(default)]
    pub daemon_epoch: Option<String>,
    #[serde(default)]
    pub vt_epoch: Option<String>,
    #[serde(default)]
    pub hub_start_sequence: Option<u64>,
    #[serde(default)]
    pub hub_end_sequence: Option<u64>,
    #[serde(default)]
    pub vt_consumed_sequence: Option<u64>,
    #[serde(default)]
    pub has_unpresented_frames: Option<bool>,
    #[serde(default)]
    pub presentation_receipt_received: Option<bool>,
}

pub fn classify_pane_liveness(snapshot: &PaneLivenessSnapshot) -> PaneLivenessVerdict {
    if !snapshot.telemetry_available {
        return PaneLivenessVerdict::Unknown;
    }

    if snapshot.reader_paused == Some(true) {
        return PaneLivenessVerdict::BlockedInReaderPaused;
    }

    if snapshot.suspended == Some(true) || snapshot.kernel_stopped == Some(true) {
        if snapshot.verified_actuation_receipt == Some(true)
            && snapshot.suspension_source.as_deref() == Some("ferryx-lifecycle")
        {
            return PaneLivenessVerdict::BlockedInAttributedSuspension;
        }
        if snapshot.kernel_stopped == Some(true)
            || snapshot.suspension_source.as_deref() == Some("external-kernel")
        {
            return PaneLivenessVerdict::BlockedInKernelStopped;
        }
        return PaneLivenessVerdict::Unknown;
    }

    let is_slow_execution = snapshot
        .executing_running_age_ms
        .is_some_and(|age| age > 250)
        || snapshot.write_pending_ms.is_some_and(|ms| ms > 250);

    if is_slow_execution {
        return PaneLivenessVerdict::BlockedInIpcWrite;
    }

    if snapshot.has_unpresented_frames == Some(true) {
        return PaneLivenessVerdict::BlockedInPresentation;
    }

    let hub_session = snapshot.session_id.as_deref();
    let vt_session = snapshot
        .vt_session_id
        .as_deref()
        .or(snapshot.session_id.as_deref());
    if let (Some(daemon_epoch), Some(vt_epoch), Some(h_sess), Some(v_sess)) = (
        snapshot.daemon_epoch.as_deref(),
        snapshot.vt_epoch.as_deref(),
        hub_session,
        vt_session,
    ) {
        if daemon_epoch == vt_epoch && h_sess == v_sess && !h_sess.is_empty() {
            if let (Some(hub_end), Some(vt_consumed)) =
                (snapshot.hub_end_sequence, snapshot.vt_consumed_sequence)
            {
                if hub_end > vt_consumed {
                    return PaneLivenessVerdict::BlockedInPresentation;
                }
            }
        }
    }

    if snapshot.queued_head_age_ms.is_some_and(|age| age > 250) {
        return PaneLivenessVerdict::BlockedInQueue;
    }

    if matches!(
        snapshot.stage.as_deref(),
        Some("dispatch") | Some("backend_write_start")
    ) || snapshot.executing_running_age_ms.is_some()
    {
        return PaneLivenessVerdict::Unknown;
    }

    if snapshot.write_success == Some(true) && snapshot.presentation_receipt_received != Some(true)
    {
        if let (Some(daemon_epoch), Some(vt_epoch), Some(h_sess), Some(v_sess)) = (
            snapshot.daemon_epoch.as_deref(),
            snapshot.vt_epoch.as_deref(),
            hub_session,
            vt_session,
        ) {
            if daemon_epoch == vt_epoch && h_sess == v_sess && !h_sess.is_empty() {
                if let (Some(hub_end), Some(vt_consumed)) =
                    (snapshot.hub_end_sequence, snapshot.vt_consumed_sequence)
                {
                    if hub_end <= vt_consumed {
                        return PaneLivenessVerdict::BlockedInPresentation;
                    }
                }
            }
        }
        return PaneLivenessVerdict::Unknown;
    }

    let has_identity = snapshot
        .session_id
        .as_ref()
        .is_some_and(|id| !id.trim().is_empty());
    let no_queued =
        snapshot.queued_head_age_ms.is_none() && snapshot.queued_count.unwrap_or(0) == 0;
    let no_executing = snapshot.executing_running_age_ms.is_none();
    let no_write_pending = snapshot.write_pending_ms.is_none();
    let is_not_stopped =
        snapshot.suspended == Some(false) && snapshot.kernel_stopped == Some(false);
    let is_not_paused = snapshot.reader_paused == Some(false);
    let is_not_lagged = snapshot.has_unpresented_frames == Some(false);

    if has_identity
        && no_queued
        && no_executing
        && no_write_pending
        && is_not_stopped
        && is_not_paused
        && is_not_lagged
    {
        PaneLivenessVerdict::Idle
    } else {
        PaneLivenessVerdict::Unknown
    }
}

#[cfg(feature = "native-terminal")]
pub fn collect_pane_liveness(
    session_id: &str,
    state: &crate::native_terminal::surface_host::NativeTerminalSurfaceHostState,
) -> PaneLivenessVerdict {
    match state.session_liveness_observation(session_id) {
        Some(snapshot) => classify_pane_liveness(&snapshot),
        None => PaneLivenessVerdict::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traffic_window_writes_one_summary_per_interval_and_only_when_nonzero() {
        let mut window = TrafficWindow {
            started_ms: 1_000,
            ..TrafficWindow::default()
        };
        assert!(
            window
                .take_summary_if_due(1_000 + TRAFFIC_SUMMARY_INTERVAL_MS)
                .is_none(),
            "nothing counted"
        );
        window.started_ms = 1_000;
        for _ in 0..3 {
            window.add(TrafficKind::Emit, "supervisor_panel_event", 40);
        }
        window.add(TrafficKind::Emit, "terminal_remote_status", 10);
        window.add(TrafficKind::Invoke, "cmd_supervisor_panel", 0);
        window.add(TrafficKind::Invoke, "cmd_supervisor_panel", 0);
        assert!(window
            .take_summary_if_due(1_000 + TRAFFIC_SUMMARY_INTERVAL_MS - 1)
            .is_none());
        let due = 1_000 + TRAFFIC_SUMMARY_INTERVAL_MS;
        let summary = window.take_summary_if_due(due).expect("a due summary");
        assert_eq!(
            summary,
            serde_json::json!({
                "event": WEBVIEW_TRAFFIC_EVENT,
                "details": {
                    "intervalMs": TRAFFIC_SUMMARY_INTERVAL_MS,
                    "emitCount": 4,
                    "emitBytes": 130,
                    "invokeCount": 2,
                    "emits": [
                        { "name": "supervisor_panel_event", "count": 3, "bytes": 120 },
                        { "name": "terminal_remote_status", "count": 1, "bytes": 10 },
                    ],
                    "invokes": [{ "name": "cmd_supervisor_panel", "count": 2 }],
                    "otherEmitCount": 0,
                    "otherInvokeCount": 0,
                    "truncated": false,
                },
            })
        );
        assert_eq!(
            window.started_ms, due,
            "the next window starts at the flush"
        );
        assert!(window.emits.is_empty() && window.invokes.is_empty());
    }

    #[test]
    fn traffic_summary_survives_sanitization_and_persists_in_release() {
        let mut emits = HashMap::new();
        for index in 0..40 {
            emits.insert(
                format!("event_with_a_fairly_long_name_{index:02}"),
                Traffic {
                    count: index,
                    bytes: 1 << 20,
                },
            );
        }
        let summary = traffic_summary(30_000, &emits, &HashMap::new()).expect("a summary");
        let details = sanitize_switch_debug_details(WEBVIEW_TRAFFIC_EVENT, &summary["details"]);
        assert_eq!(
            details, summary["details"],
            "every summary key is allowlisted"
        );
        assert_eq!(
            details["emits"].as_array().map(Vec::len),
            Some(TRAFFIC_SUMMARY_TOP)
        );
        assert_eq!(
            details["emits"][0]["name"],
            "event_with_a_fairly_long_name_39"
        );
        assert_eq!(
            details["otherEmitCount"],
            (0..40 - TRAFFIC_SUMMARY_TOP as u64).sum::<u64>()
        );
        assert_eq!(details["otherInvokeCount"], 0);
        assert_eq!(details["truncated"], true);
        assert!(serde_json::to_string(&summary).unwrap().len() < MAX_ENTRY_BYTES);
        assert!(should_persist_to_disk_entry(false, WEBVIEW_TRAFFIC_EVENT));
        assert!(should_persist_to_disk_entry(false, "app.perf.frontend"));
    }

    #[test]
    fn traffic_summary_with_long_names_fits_the_entry_cap_and_persists() {
        let long = |kind: &str, index: u64| format!("{kind}_{}_{index:02}", "n".repeat(120));
        let mut emits = HashMap::new();
        let mut invokes = HashMap::new();
        for index in 0..TRAFFIC_SUMMARY_TOP as u64 {
            emits.insert(
                long("emit", index),
                Traffic {
                    count: index + 1,
                    bytes: u64::MAX / 64,
                },
            );
            invokes.insert(
                long("invoke", index),
                Traffic {
                    count: index + 1,
                    bytes: 0,
                },
            );
        }
        let summary = traffic_summary(u64::MAX, &emits, &invokes).expect("a summary");
        let details = sanitize_switch_debug_details(WEBVIEW_TRAFFIC_EVENT, &summary["details"]);
        assert_eq!(
            details, summary["details"],
            "every summary key is allowlisted"
        );
        assert_eq!(
            details["truncated"], true,
            "rows were folded to fit the budget"
        );
        let listed = |key: &str| -> (usize, u64) {
            let rows = details[key].as_array().expect("rows");
            (
                rows.len(),
                rows.iter()
                    .map(|row| row["count"].as_u64().expect("count"))
                    .sum(),
            )
        };
        let (emit_rows, listed_emits) = listed("emits");
        let (invoke_rows, listed_invokes) = listed("invokes");
        assert!(emit_rows < TRAFFIC_SUMMARY_TOP && invoke_rows < TRAFFIC_SUMMARY_TOP);
        let total: u64 = (1..=TRAFFIC_SUMMARY_TOP as u64).sum();
        assert_eq!(details["emitCount"], total);
        assert_eq!(details["invokeCount"], total);
        assert_eq!(
            listed_emits + details["otherEmitCount"].as_u64().unwrap(),
            total,
            "emit counts conserved"
        );
        assert_eq!(
            listed_invokes + details["otherInvokeCount"].as_u64().unwrap(),
            total,
            "invoke counts conserved"
        );
        assert!(details.to_string().len() <= TRAFFIC_DETAILS_BUDGET_BYTES);

        // The widest envelope the native sink can wrap it in must still be written.
        let _slots = SINK_METRICS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let drops_before = debug_sink_drop_count();
        let root = tempfile::tempdir().expect("owned sink root");
        let entry = SwitchDebugEntry {
            run_id: "native-0123abcd".into(),
            sequence: u64::MAX,
            event: WEBVIEW_TRAFFIC_EVENT.into(),
            wall_time_ms: 1_765_612_345_678.123_4,
            details: details.clone(),
        };
        let file_name = switch_debug_file_for_event(WEBVIEW_TRAFFIC_EVENT);
        append_switch_debug_entry(root.path(), file_name, &entry)
            .expect("the summary is persisted");
        assert_eq!(
            debug_sink_drop_count(),
            drops_before,
            "the size cap dropped nothing"
        );
        let text =
            std::fs::read_to_string(switch_debug_path(root.path(), file_name)).expect("read sink");
        let written: Vec<SwitchDebugEntry> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSONL record"))
            .collect();
        assert_eq!(written.len(), 1, "exactly the one summary line");
        assert_eq!(
            (
                written[0].event.as_str(),
                written[0].sequence,
                &written[0].details
            ),
            (WEBVIEW_TRAFFIC_EVENT, u64::MAX, &details)
        );
        close_cached_switch_debug_files();
        root.close().expect("remove owned sink");
    }

    #[test]
    fn recovery_summary_survives_sanitization_and_persists_in_release() {
        let details = serde_json::json!({
            "intervalMs": 30_000,
            "sessions": [{
                "backendSessionId": "sess-a", "attempt": 2, "rearm": 1, "probe": 2, "paused": 0,
                "resumed": 0, "lastState": "disconnected", "lastFailureKind": "transport",
            }],
            "acks": [{
                "backendSessionId": "sess-b", "sent": 1, "skipped": 0, "ok": 0, "error": 2,
                "codes": [{ "code": "TIMEOUT", "count": 2 }],
            }],
        });
        assert_eq!(
            sanitize_switch_debug_details("app.perf.recovery", &details),
            details
        );
        assert!(should_persist_to_disk_entry(false, "app.perf.recovery"));
        let error_object =
            serde_json::json!({ "error": { "code": "timeout", "message": "secret" } });
        assert_eq!(
            sanitize_switch_debug_details("x", &error_object),
            serde_json::json!({ "errorCode": "TIMEOUT" }),
            "a non-numeric error is still reduced to its code"
        );
    }

    #[test]
    fn parsed_entries_append_to_injected_portable_root() {
        let root = tempfile::tempdir().expect("owned sink root");
        let path = switch_debug_path(root.path(), SWITCH_DEBUG_FILE);
        assert_eq!(path.parent(), Some(root.path()));
        let wire = serde_json::json!({
            "runId": "p02-owned", "sequence": 7, "event": "wheel.receipt",
            "wallTimeMs": 123.0, "details": {"cell": [2, 3], "ctrl": true}
        });
        let entry: SwitchDebugEntry = serde_json::from_value(wire.clone()).expect("parsed event");
        append_switch_debug_entry(root.path(), SWITCH_DEBUG_FILE, &entry).expect("first append");
        append_switch_debug_entry(root.path(), SWITCH_DEBUG_FILE, &entry).expect("second append");
        let text = std::fs::read_to_string(path).expect("read actual sink");
        let entries: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSONL record"))
            .collect();
        assert_eq!(entries, vec![wire.clone(), wire]);
        close_cached_switch_debug_files();
        root.close().expect("remove owned sink");
    }

    #[test]
    fn invalid_sink_root_returns_error() {
        let root = tempfile::tempdir().expect("owned sink root");
        let invalid = root.path().join("file-not-directory");
        assert_eq!(
            switch_debug_path(&invalid, SWITCH_DEBUG_FILE).parent(),
            Some(invalid.as_path())
        );
        std::fs::write(&invalid, b"sentinel").expect("create non-directory");
        assert!(append_switch_debug_entry(
            &invalid,
            SWITCH_DEBUG_FILE,
            &serde_json::json!({"event": "test"})
        )
        .is_err());
        assert_eq!(std::fs::read(&invalid).expect("read sentinel"), b"sentinel");
        root.close().expect("remove owned sink");
    }

    #[test]
    fn debug_builds_always_trace() {
        assert!(switch_debug_sink_enabled(true, None));
    }

    #[test]
    fn release_builds_stay_silent_by_default() {
        assert!(!switch_debug_sink_enabled(false, None));
        assert!(should_persist_entry(false, "terminal.surface.input.sent"));
        assert!(should_persist_entry(
            false,
            "terminal.surface.input.dropped.overflow"
        ));
        assert!(should_persist_entry(
            false,
            "terminal.surface.input.dropped.outage"
        ));
        assert!(should_persist_entry(
            false,
            "terminal.surface.input.gate.unclaimed"
        ));
        assert!(should_persist_entry(false, "terminal.surface.input.slow"));
        assert!(should_persist_entry(
            false,
            "terminal.surface.input.in_flight_slow"
        ));
        assert!(should_persist_entry(
            false,
            "terminal.surface.input.backend.slow"
        ));
        assert!(should_persist_entry(
            false,
            "terminal.surface.input.stage.slow"
        ));
        assert!(should_persist_entry(
            false,
            "terminal.surface.input.stall.resolved"
        ));
        assert!(should_persist_entry(false, "app.watchdog.hang_detected"));
        assert!(should_persist_entry(false, "app.watchdog.recovered"));
        assert!(should_persist_entry(false, "terminal.render.attach"));
        assert!(should_persist_entry(false, "terminal.render.reattach"));
        assert!(should_persist_entry(false, "terminal.render.redraw"));
        assert!(should_persist_entry(false, "terminal.open.discarded"));
        assert!(should_persist_entry(false, "project.register.error"));
        assert!(should_persist_entry(false, "terminal.surface.attach.error"));
        assert!(should_persist_entry(false, "terminal.surface.bounds.error"));
        assert!(should_persist_entry(false, "terminal.surface.bounds.start"));
        assert!(should_persist_entry(
            false,
            "terminal.surface.detach.complete"
        ));
        assert!(should_persist_entry(false, "terminal.surface.cover"));
        assert!(!should_persist_entry(false, "terminal.lifecycle.present"));
    }

    #[test]
    fn release_builds_persist_worktree_and_workspace_navigation() {
        assert!(should_persist_entry(false, "worktree.select.requested"));
        assert!(should_persist_entry(
            false,
            "worktree.ensure.restore-parked"
        ));
        assert!(should_persist_entry(false, "worktree.refresh.listed"));
        assert!(should_persist_entry(false, "workspace.store.swap"));
        assert!(should_persist_entry(false, "workspace.restore.complete"));
        assert!(!should_persist_entry(false, "workspace.render"));
    }

    #[test]
    fn navigation_identity_details_survive_sanitization() {
        let raw = serde_json::json!({
            "currentWorkspaceId": "lectures",
            "ownerWorkspaceId": "mahoquot",
            "worktreePath": "/repo/mahoquot",
            "listedPaths": ["/repo/lectures"],
            "tabCount": 2,
            "message": "free-form error text",
        });
        let sanitized = sanitize_switch_debug_details("worktree.select.requested", &raw);
        assert_eq!(
            sanitized.get("currentWorkspaceId").and_then(Value::as_str),
            Some("lectures")
        );
        assert_eq!(
            sanitized.get("ownerWorkspaceId").and_then(Value::as_str),
            Some("mahoquot")
        );
        assert_eq!(
            sanitized.get("worktreePath").and_then(Value::as_str),
            Some("/repo/mahoquot")
        );
        assert_eq!(
            sanitized.get("listedPaths"),
            Some(&serde_json::json!(["/repo/lectures"]))
        );
        assert_eq!(sanitized.get("tabCount").and_then(Value::as_u64), Some(2));
        assert_eq!(sanitized.get("message"), None);
    }

    #[test]
    fn render_receipts_rotate_in_their_own_file() {
        let root = tempfile::tempdir().expect("owned sink root");
        let render = SwitchDebugEntry {
            run_id: "r".into(),
            sequence: 1,
            event: "terminal.render.vt_consumed".into(),
            wall_time_ms: 1.0,
            details: serde_json::json!({"consumedSequence": 1}),
        };
        let lifecycle = SwitchDebugEntry {
            event: "worktree.select.requested".into(),
            ..render.clone()
        };
        for entry in [&render, &lifecycle] {
            append_switch_debug_entry(
                root.path(),
                switch_debug_file_for_event(&entry.event),
                entry,
            )
            .expect("append");
        }
        let main = std::fs::read_to_string(root.path().join(SWITCH_DEBUG_FILE)).expect("main log");
        let render_log = std::fs::read_to_string(root.path().join(SWITCH_DEBUG_RENDER_FILE))
            .expect("render log");
        assert!(main.contains("worktree.select.requested") && !main.contains("vt_consumed"));
        assert!(render_log.contains("vt_consumed") && !render_log.contains("worktree.select"));

        close_cached_switch_debug_files();
        std::fs::write(
            root.path().join(SWITCH_DEBUG_RENDER_FILE),
            vec![b'x'; MAX_LOG_FILE_BYTES as usize],
        )
        .expect("fill render log");
        append_switch_debug_entry(root.path(), SWITCH_DEBUG_RENDER_FILE, &render).expect("rotate");
        assert!(root
            .path()
            .join(format!("{SWITCH_DEBUG_RENDER_FILE}.1"))
            .exists());
        let main_after =
            std::fs::read_to_string(root.path().join(SWITCH_DEBUG_FILE)).expect("main log");
        assert_eq!(
            main_after, main,
            "render rotation must not touch the lifecycle log"
        );
        close_cached_switch_debug_files();
        root.close().expect("remove owned sink");
    }

    #[test]
    fn release_builds_trace_when_opted_in() {
        assert!(switch_debug_sink_enabled(false, Some("1")));
    }

    #[test]
    fn release_builds_ignore_any_other_flag_value() {
        assert!(!switch_debug_sink_enabled(false, Some("true")));
        assert!(!switch_debug_sink_enabled(false, Some("0")));
    }

    /// The per-keystroke and per-frame events are the disk cost of a release build. Without the
    /// `FERRYX_SWITCH_DEBUG=1` opt-in they must never reach the sink, however allowlisted they are
    /// in `should_persist_entry`.
    #[test]
    fn release_builds_drop_high_frequency_events_unless_opted_in() {
        for event in [
            "terminal.surface.input.accepted",
            "terminal.surface.input.dispatch",
            "terminal.surface.input.sent",
            "terminal.surface.input.stage.backend_write_start",
            "terminal.surface.input.stage.backend_write",
            "terminal.surface.input.stage.backend_write_result",
            "terminal.surface.presented",
            "terminal.surface.presentation.receipt",
            "terminal.render.vt_consumed",
        ] {
            assert!(
                is_high_frequency_event(event),
                "{event} must be classified as high frequency"
            );
            assert!(
                !should_persist_to_disk_entry(false, event),
                "a release build must not persist {event} without the opt-in"
            );
            // The opt-in restores full fidelity, and so does a debug build.
            assert!(should_persist_to_disk_entry(true, event));
        }
    }

    /// The gate must not swallow the rare events that make a release log useful: errors, drops,
    /// stalls, watchdog findings, and slow-stage anomalies all still persist by default.
    #[test]
    fn release_builds_keep_rare_and_anomaly_events() {
        for event in [
            "terminal.surface.input.failed",
            "terminal.surface.input.error.recovering",
            "terminal.surface.input.dropped.overflow",
            "terminal.surface.input.gate.unclaimed",
            "terminal.surface.input.slow",
            "terminal.surface.input.in_flight_slow",
            "terminal.surface.input.stall.resolved",
            "terminal.surface.input.stage.slow",
            "app.watchdog.hang_detected",
            "terminal.render.attach",
            "worktree.select.requested",
            "terminal.open.discarded",
        ] {
            assert!(
                !is_high_frequency_event(event),
                "{event} is rare and must stay outside the high-frequency set"
            );
            assert!(
                should_persist_to_disk_entry(false, event),
                "a release build must still persist {event}"
            );
        }
    }
}

#[cfg(test)]
mod pane_liveness_diagnostics_tests {
    use super::*;
    use crate::daemon::protocol::{DaemonResponse, DaemonSessionDetails};

    #[test]
    fn pane_liveness_diagnostics_release_allowlist_filtering() {
        assert!(is_release_persisted_event(
            "terminal.surface.input.accepted"
        ));
        assert!(is_release_persisted_event(
            "terminal.surface.input.dispatch"
        ));
        assert!(is_release_persisted_event(
            "terminal.surface.input.stage.backend_write_start"
        ));
        assert!(is_release_persisted_event(
            "terminal.surface.input.stage.backend_write"
        ));
        assert!(!is_release_persisted_event("terminal.render.vt_consumed"));
        // Per-chunk render receipts are debug-only: a release build must not write one per
        // output chunk, through the allowlist or the terminal.render.* prefix.
        assert!(!should_persist_entry(false, "terminal.render.vt_consumed"));
        assert!(should_persist_entry(true, "terminal.render.vt_consumed"));
        assert!(is_release_persisted_event(
            "terminal.surface.presentation.receipt"
        ));
        assert!(is_release_persisted_event("terminal.surface.presented"));
        assert!(!is_release_persisted_event("project.select"));
        assert!(!is_release_persisted_event("workspace.swap"));
        assert!(!is_release_persisted_event("arbitrary.event"));
    }

    #[test]
    fn pane_liveness_diagnostics_sink_concurrency_and_drop_accounting() {
        let _slots = SINK_METRICS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        reset_debug_sink_metrics_for_test();
        let mut guards = Vec::new();
        for _ in 0..MAX_CONCURRENT_SINK_TASKS {
            let guard = SinkTaskGuard::try_acquire().expect("acquire slot within bound");
            guards.push(guard);
        }
        assert_eq!(debug_sink_in_flight(), MAX_CONCURRENT_SINK_TASKS);
        assert_eq!(debug_sink_drop_count(), 0);

        let rejected = SinkTaskGuard::try_acquire();
        assert!(rejected.is_none());
        assert_eq!(debug_sink_drop_count(), 1);

        drop(guards.pop());
        assert_eq!(debug_sink_in_flight(), MAX_CONCURRENT_SINK_TASKS - 1);

        let reacquired = SinkTaskGuard::try_acquire().expect("slot freed after drop");
        guards.push(reacquired);
        assert_eq!(debug_sink_in_flight(), MAX_CONCURRENT_SINK_TASKS);
        assert_eq!(debug_sink_drop_count(), 1);

        drop(guards);
        assert_eq!(debug_sink_in_flight(), 0);
    }

    #[test]
    fn pane_liveness_diagnostics_entry_size_bound() {
        let _slots = SINK_METRICS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        reset_debug_sink_metrics_for_test();
        let root = tempfile::tempdir().expect("owned sink root");
        let valid_entry = SwitchDebugEntry {
            run_id: "test-run".into(),
            sequence: 1,
            event: "terminal.surface.input.accepted".into(),
            wall_time_ms: 1000.0,
            details: serde_json::json!({"operationId": "req-1"}),
        };
        append_switch_debug_entry(root.path(), SWITCH_DEBUG_FILE, &valid_entry)
            .expect("append within bound");

        let oversized_text = "x".repeat(MAX_ENTRY_BYTES + 100);
        let oversized_entry = SwitchDebugEntry {
            run_id: "test-run".into(),
            sequence: 2,
            event: "terminal.surface.input.accepted".into(),
            wall_time_ms: 1001.0,
            details: serde_json::json!({"operationId": oversized_text}),
        };
        let err = append_switch_debug_entry(root.path(), SWITCH_DEBUG_FILE, &oversized_entry);
        assert!(err.is_err());
        assert_eq!(debug_sink_drop_count(), 1);
        close_cached_switch_debug_files();
        root.close().expect("remove owned sink");
    }

    #[cfg(feature = "desktop")]
    #[test]
    fn switch_debug_log_batch_rejects_oversize_and_keeps_order() {
        let _slots = SINK_METRICS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let root = tempfile::tempdir().expect("owned sink root");
        let operation_id = format!("switch-debug-batch-{}", uuid::Uuid::new_v4());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let _hook = {
            let seen = Arc::clone(&seen);
            set_scoped_sink_for_operation(&operation_id, move |entry| {
                seen.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(entry.sequence);
            })
        };
        let event = "terminal.surface.presented";
        let batch = |count: u64| -> Vec<SwitchDebugEntry> {
            (1..=count)
                .map(|sequence| SwitchDebugEntry {
                    run_id: "batch-run".into(),
                    sequence,
                    event: event.into(),
                    wall_time_ms: sequence as f64,
                    details: serde_json::json!({"operationId": operation_id}),
                })
                .collect()
        };

        let oversize = MAX_SWITCH_DEBUG_BATCH_ENTRIES as u64 + 1;
        let error = tauri::async_runtime::block_on(log_switch_debug_entries(
            root.path().to_path_buf(),
            batch(oversize),
        ))
        .expect_err("oversize batch is refused");
        assert_eq!(error.code, IpcErrorCode::InvalidRequest);
        assert_eq!(
            error.details,
            Some(serde_json::json!({
                "maxEntries": MAX_SWITCH_DEBUG_BATCH_ENTRIES,
                "entries": oversize,
            }))
        );
        assert!(
            seen.lock().unwrap().is_empty(),
            "a refused batch persists nothing"
        );

        let count = MAX_SWITCH_DEBUG_BATCH_ENTRIES as u64;
        tauri::async_runtime::block_on(log_switch_debug_entries(
            root.path().to_path_buf(),
            batch(count),
        ))
        .expect("batch at the limit persists");
        let expected: Vec<u64> = (1..=count).collect();
        assert_eq!(
            *seen.lock().unwrap(),
            expected,
            "scoped sink sees batch order"
        );
        let text = std::fs::read_to_string(switch_debug_path(
            root.path(),
            switch_debug_file_for_event(event),
        ))
        .expect("read batch sink");
        let written: Vec<u64> = text
            .lines()
            .map(|line| {
                serde_json::from_str::<SwitchDebugEntry>(line)
                    .expect("JSONL record")
                    .sequence
            })
            .collect();
        assert_eq!(written, expected, "file keeps batch order");
        close_cached_switch_debug_files();
        root.close().expect("remove owned sink");
    }

    #[test]
    fn pane_liveness_diagnostics_sanitization_removes_sensitive_payloads() {
        let raw = serde_json::json!({
            "operationId": "req-42",
            "text": "my-secret-password",
            "keyEvent": {"key": "Enter", "code": 13},
            "clipboard": "sensitive clipboard content",
            "command": "rm -rf /",
            "preedit": "korean-text",
            "error": "Error: /Users/indo/secret/file.rs:42: failed",
            "nested": {
                "command": "sh -c evil",
                "operationId": "nested-req",
            },
            "backendSessionId": "sess-uuid-1",
        });
        let sanitized = sanitize_switch_debug_details("terminal.surface.input.accepted", &raw);
        assert_eq!(
            sanitized.get("operationId").and_then(Value::as_str),
            Some("req-42")
        );
        assert_eq!(
            sanitized.get("backendSessionId").and_then(Value::as_str),
            Some("sess-uuid-1")
        );
        assert_eq!(sanitized.get("text"), None);
        assert_eq!(
            sanitized.get("textLength").and_then(Value::as_u64),
            Some(18)
        );
        assert_eq!(sanitized.get("keyEvent"), None);
        assert_eq!(
            sanitized.get("keyEventPresent").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(sanitized.get("clipboard"), None);
        assert_eq!(
            sanitized.get("clipboardLength").and_then(Value::as_u64),
            Some(27)
        );
        assert_eq!(sanitized.get("command"), None);
        assert_eq!(
            sanitized.get("commandLength").and_then(Value::as_u64),
            Some(8)
        );
        assert_eq!(sanitized.get("preedit"), None);
        assert_eq!(
            sanitized.get("preeditLength").and_then(Value::as_u64),
            Some(11)
        );
        assert_eq!(
            sanitized.get("errorCode").and_then(Value::as_str),
            Some("UNKNOWN_ERROR")
        );
        let nested = sanitized.get("nested").and_then(Value::as_object).unwrap();
        assert_eq!(nested.get("command"), None);
        assert_eq!(
            nested.get("commandLength").and_then(Value::as_u64),
            Some(10)
        );
        assert_eq!(
            nested.get("operationId").and_then(Value::as_str),
            Some("nested-req")
        );
    }

    #[test]
    fn pane_liveness_diagnostics_held_writer_precedence() {
        let held_snapshot = PaneLivenessSnapshot {
            telemetry_available: true,
            session_id: Some("session-barrier".into()),
            stage: Some("backend_write_start".into()),
            executing_running_age_ms: Some(300),
            queued_head_age_ms: Some(500),
            ..Default::default()
        };
        assert_eq!(
            classify_pane_liveness(&held_snapshot),
            PaneLivenessVerdict::BlockedInIpcWrite
        );

        let released_snapshot = PaneLivenessSnapshot {
            telemetry_available: true,
            session_id: Some("session-barrier".into()),
            stage: None,
            executing_running_age_ms: None,
            queued_head_age_ms: None,
            queued_count: Some(0),
            reader_paused: Some(false),
            kernel_stopped: Some(false),
            suspended: Some(false),
            has_unpresented_frames: Some(false),
            ..Default::default()
        };
        assert_eq!(
            classify_pane_liveness(&released_snapshot),
            PaneLivenessVerdict::Idle
        );
    }

    #[test]
    fn pane_liveness_diagnostics_prearmed_held_reader_barrier() {
        let paused_snapshot = PaneLivenessSnapshot {
            telemetry_available: true,
            session_id: Some("session-reader-barrier".into()),
            reader_paused: Some(true),
            queued_head_age_ms: Some(400),
            ..Default::default()
        };
        assert_eq!(
            classify_pane_liveness(&paused_snapshot),
            PaneLivenessVerdict::BlockedInReaderPaused
        );

        let resumed_snapshot = PaneLivenessSnapshot {
            telemetry_available: true,
            session_id: Some("session-reader-barrier".into()),
            reader_paused: Some(false),
            queued_head_age_ms: Some(400),
            ..Default::default()
        };
        assert_eq!(
            classify_pane_liveness(&resumed_snapshot),
            PaneLivenessVerdict::BlockedInQueue
        );
    }

    #[test]
    fn pane_liveness_diagnostics_full_wire_envelope_codec() {
        let legacy_wire = r#"{
            "type": "describeSessionOk",
            "session": {
                "sessionId": "legacy-session-1",
                "cols": 80,
                "rows": 24,
                "running": true
            }
        }"#;
        let decoded_legacy: DaemonResponse =
            serde_json::from_str(legacy_wire).expect("decode legacy DaemonResponse envelope");
        match decoded_legacy {
            DaemonResponse::DescribeSessionOk { session, .. } => {
                assert_eq!(session.session_id, "legacy-session-1");
                assert!(session.running);
                assert!(!session.suspended);
                assert_eq!(session.reader_paused, None);
                assert_eq!(session.kernel_stopped, None);
                assert_eq!(session.registry_suspended, None);
                assert_eq!(session.suspension_source, None);
            }
            _ => panic!("expected DescribeSessionOk"),
        }

        let new_wire = r#"{
            "type": "describeSessionOk",
            "session": {
                "sessionId": "new-session-1",
                "cols": 120,
                "rows": 40,
                "running": true,
                "readerPaused": true,
                "kernelStopped": false,
                "registrySuspended": true,
                "suspensionSource": "unknown"
            }
        }"#;
        let decoded_new: DaemonResponse = serde_json::from_str(new_wire)
            .expect("decode new DaemonResponse envelope with diagnostics");
        match decoded_new {
            DaemonResponse::DescribeSessionOk { session, .. } => {
                assert_eq!(session.session_id, "new-session-1");
                assert_eq!(session.reader_paused, Some(true));
                assert_eq!(session.kernel_stopped, Some(false));
                assert_eq!(session.registry_suspended, Some(true));
                assert_eq!(session.suspension_source.as_deref(), Some("unknown"));
            }
            _ => panic!("expected DescribeSessionOk"),
        }

        let details =
            DaemonSessionDetails::new(crate::daemon::protocol::DaemonSessionDetailsParams {
                session_id: "sess-compat".into(),
                workspace_id: Some("ws-1".into()),
                worktree: None,
                cwd: Some("/path".into()),
                cols: 80,
                rows: 24,
                running: true,
                start_sequence: Some(1),
                end_sequence: Some(10),
                last_output_age_ms: None,
                suspended: false,
            });
        let resp = DaemonResponse::DescribeSessionOk {
            session: details,
            daemon_epoch: None,
        };
        let serialized_wire =
            serde_json::to_string(&resp).expect("serialize DaemonResponse envelope");
        assert!(!serialized_wire.contains("readerPaused"));
        assert!(!serialized_wire.contains("kernelStopped"));
        assert!(!serialized_wire.contains("registrySuspended"));
        assert!(!serialized_wire.contains("suspensionSource"));
    }
}
