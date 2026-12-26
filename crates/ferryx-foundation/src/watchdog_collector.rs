//! Main-thread hang evidence collector and stall detection state machine (Tauri-free core
//! of `crate::watchdog`).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// Sentinel default snapshot tag set by [`WatchdogConfig::default`]; the desktop shell replaces
/// it with the app's own `CARGO_PKG_VERSION` when launching the watchdog thread.
pub const DEFAULT_SNAPSHOT_TAG: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HangEvidence {
    pub pid: u32,
    pub process_name: String,
    pub version: String,
    pub snapshot_tag: String,
    pub wall_time_ms: f64,
    pub hang_duration_ms: u64,
    pub threshold_ms: u64,
    pub capture_strategy: String,
    pub sample_output_path: Option<String>,
    pub metadata_path: Option<String>,
    pub status: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform_diagnostics: Option<Value>,
}

pub fn default_hang_reports_dir() -> PathBuf {
    std::env::temp_dir().join("ferryx-hang-reports")
}

pub fn collect_hang_evidence(
    pid: u32,
    version: &str,
    snapshot_tag: &str,
    hang_duration_ms: u64,
    threshold_ms: u64,
    output_dir: Option<&Path>,
) -> HangEvidence {
    let process_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_else(|| "ferryx".to_string());

    let wall_time_ms = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0);

    let base_dir = output_dir
        .map(|p| p.to_path_buf())
        .unwrap_or_else(default_hang_reports_dir);

    if let Err(err) = std::fs::create_dir_all(&base_dir) {
        tracing::warn!(?err, path = %base_dir.display(), "Failed to create hang reports directory");
    }

    let timestamp_u64 = wall_time_ms as u64;
    let sample_file = base_dir.join(format!("ferryx-hang-{pid}-{timestamp_u64}.sample.txt"));
    let meta_file = base_dir.join(format!("ferryx-hang-{pid}-{timestamp_u64}.json"));
    let meta_path_str = meta_file.to_string_lossy().to_string();

    let initial_summary = format!(
        "Main thread unresponsive for {hang_duration_ms}ms (threshold {threshold_ms}ms) in PID {pid} [{version}, snapshot {snapshot_tag}]; detection recorded, capture in progress"
    );

    let mut evidence = HangEvidence {
        pid,
        process_name,
        version: version.to_string(),
        snapshot_tag: snapshot_tag.to_string(),
        wall_time_ms,
        hang_duration_ms,
        threshold_ms,
        capture_strategy: "pending".to_string(),
        sample_output_path: None,
        metadata_path: Some(meta_path_str.clone()),
        status: "Detected".to_string(),
        summary: initial_summary,
        platform_diagnostics: None,
    };

    let initial_write_res = match serde_json::to_string_pretty(&evidence) {
        Ok(json_content) => std::fs::write(&meta_file, json_content),
        Err(err) => Err(std::io::Error::other(err)),
    };

    if let Err(err) = initial_write_res {
        tracing::warn!(?err, path = %meta_file.display(), "Failed to write initial hang metadata file");
        evidence.metadata_path = None;
        evidence.status = "Failed".to_string();
        evidence.summary = format!(
            "Failed to write metadata file for PID {pid} to {}: {err}",
            meta_file.display()
        );
        evidence.platform_diagnostics = Some(serde_json::json!({
            "metadataWriteError": err.to_string(),
        }));
        crate::debug::log_native_switch_debug(serde_json::json!({
            "event": "app.watchdog.hang_detected",
            "runId": "watchdog",
            "sequence": 0,
            "wallTimeMs": wall_time_ms,
            "details": {
                "pid": evidence.pid,
                "version": evidence.version,
                "snapshotTag": evidence.snapshot_tag,
                "hangDurationMs": evidence.hang_duration_ms,
                "thresholdMs": evidence.threshold_ms,
                "status": evidence.status,
                "strategy": evidence.capture_strategy,
                "samplePath": evidence.sample_output_path,
                "metadataPath": evidence.metadata_path,
            }
        }));
        return evidence;
    }

    let (capture_strategy, status, sample_output_path, platform_diagnostics) =
        capture_platform_stack(pid, &sample_file);

    evidence.capture_strategy = capture_strategy;
    evidence.status = status;
    evidence.sample_output_path = sample_output_path;
    evidence.platform_diagnostics = platform_diagnostics;
    evidence.summary = format!(
        "Main thread unresponsive for {hang_duration_ms}ms (threshold {threshold_ms}ms) in PID {pid} [{version}, snapshot {snapshot_tag}]; status={}",
        evidence.status
    );

    match serde_json::to_string_pretty(&evidence) {
        Ok(json_content) => {
            if let Err(err) = std::fs::write(&meta_file, json_content) {
                tracing::warn!(?err, path = %meta_file.display(), "Failed to update hang metadata file");
                evidence.metadata_path = None;
                evidence.status = "Failed".to_string();
                evidence.platform_diagnostics = Some(serde_json::json!({
                    "metadataUpdateError": err.to_string(),
                }));
            }
        }
        Err(err) => {
            evidence.status = "Failed".to_string();
            evidence.metadata_path = None;
            evidence.platform_diagnostics = Some(serde_json::json!({
                "metadataSerializeError": err.to_string(),
            }));
        }
    }

    crate::debug::log_native_switch_debug(serde_json::json!({
        "event": "app.watchdog.hang_detected",
        "runId": "watchdog",
        "sequence": 0,
        "wallTimeMs": wall_time_ms,
        "details": {
            "pid": evidence.pid,
            "version": evidence.version,
            "snapshotTag": evidence.snapshot_tag,
            "hangDurationMs": evidence.hang_duration_ms,
            "thresholdMs": evidence.threshold_ms,
            "status": evidence.status,
            "strategy": evidence.capture_strategy,
            "samplePath": evidence.sample_output_path,
            "metadataPath": evidence.metadata_path,
        }
    }));

    evidence
}

#[cfg(target_os = "macos")]
fn capture_platform_stack(
    pid: u32,
    sample_file: &Path,
) -> (String, String, Option<String>, Option<Value>) {
    let strategy = "macos-sample".to_string();
    let sample_bin = Path::new("/usr/bin/sample");
    if !sample_bin.exists() {
        let fallback_msg =
            format!("macOS sample binary not found at /usr/bin/sample for PID {pid}\n");
        return match std::fs::write(sample_file, fallback_msg) {
            Ok(()) => (
                strategy,
                "Fallback".to_string(),
                Some(sample_file.to_string_lossy().to_string()),
                Some(serde_json::json!({ "error": "/usr/bin/sample missing" })),
            ),
            Err(err) => (
                strategy,
                "Failed".to_string(),
                None,
                Some(serde_json::json!({
                    "error": "/usr/bin/sample missing",
                    "writeError": err.to_string(),
                })),
            ),
        };
    }

    let spawn_res = std::process::Command::new(sample_bin)
        .arg(pid.to_string())
        .arg("1")
        .arg("-file")
        .arg(sample_file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();

    let mut child = match spawn_res {
        Ok(c) => c,
        Err(err) => {
            let fallback_content = format!("Failed to spawn /usr/bin/sample: {err}\n");
            return match std::fs::write(sample_file, fallback_content) {
                Ok(()) => (
                    strategy,
                    "Fallback".to_string(),
                    Some(sample_file.to_string_lossy().to_string()),
                    Some(serde_json::json!({ "spawnError": err.to_string() })),
                ),
                Err(write_err) => (
                    strategy,
                    "Failed".to_string(),
                    None,
                    Some(serde_json::json!({
                        "spawnError": err.to_string(),
                        "writeError": write_err.to_string(),
                    })),
                ),
            };
        }
    };

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut finished_status = None;

    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => {
                finished_status = Some(status);
                break;
            }
            Ok(None) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let fallback = format!("Wait error on sample child: {err}\n");
                return match std::fs::write(sample_file, fallback) {
                    Ok(()) => (
                        strategy,
                        "Fallback".to_string(),
                        Some(sample_file.to_string_lossy().to_string()),
                        Some(serde_json::json!({ "waitError": err.to_string() })),
                    ),
                    Err(w_err) => (
                        strategy,
                        "Failed".to_string(),
                        None,
                        Some(serde_json::json!({
                            "waitError": err.to_string(),
                            "writeError": w_err.to_string(),
                        })),
                    ),
                };
            }
        }
    }

    let status = match finished_status {
        Some(st) => st,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            let timeout_msg = format!("macOS sample child timed out after 10s for PID {pid}\n");
            return match std::fs::write(sample_file, timeout_msg) {
                Ok(()) => (
                    strategy,
                    "Fallback".to_string(),
                    Some(sample_file.to_string_lossy().to_string()),
                    Some(serde_json::json!({ "error": "sample command timed out" })),
                ),
                Err(w_err) => (
                    strategy,
                    "Failed".to_string(),
                    None,
                    Some(serde_json::json!({
                        "error": "sample command timed out",
                        "writeError": w_err.to_string(),
                    })),
                ),
            };
        }
    };

    if status.success() && sample_file.exists() {
        (
            strategy,
            "Captured".to_string(),
            Some(sample_file.to_string_lossy().to_string()),
            Some(serde_json::json!({
                "exitCode": status.code(),
            })),
        )
    } else {
        let fallback_content = format!(
            "macOS sample command exited with non-zero code {:?}\n",
            status.code()
        );
        match std::fs::write(sample_file, fallback_content) {
            Ok(()) => (
                strategy,
                "Fallback".to_string(),
                Some(sample_file.to_string_lossy().to_string()),
                Some(serde_json::json!({
                    "exitCode": status.code(),
                })),
            ),
            Err(w_err) => (
                strategy,
                "Failed".to_string(),
                None,
                Some(serde_json::json!({
                    "exitCode": status.code(),
                    "writeError": w_err.to_string(),
                })),
            ),
        }
    }
}

#[cfg(target_os = "linux")]
fn capture_platform_stack(
    pid: u32,
    sample_file: &Path,
) -> (String, String, Option<String>, Option<Value>) {
    let strategy = "linux-proc".to_string();
    let mut diagnostics = serde_json::Map::new();
    let mut report = format!("Linux Process Diagnostics for PID {pid}\n");

    let status_path = format!("/proc/{pid}/status");
    if let Ok(content) = std::fs::read_to_string(&status_path) {
        report.push_str("\n--- /proc/pid/status ---\n");
        report.push_str(&content);
        diagnostics.insert("statusRead".to_string(), Value::Bool(true));
    }

    let wchan_path = format!("/proc/{pid}/wchan");
    if let Ok(wchan) = std::fs::read_to_string(&wchan_path) {
        report.push_str("\n--- /proc/pid/wchan ---\n");
        report.push_str(&wchan);
        diagnostics.insert("wchan".to_string(), Value::String(wchan.trim().to_string()));
    }

    let stack_path = format!("/proc/{pid}/stack");
    if let Ok(stack) = std::fs::read_to_string(&stack_path) {
        report.push_str("\n--- /proc/pid/stack ---\n");
        report.push_str(&stack);
        diagnostics.insert("kernelStackAvailable".to_string(), Value::Bool(true));
    }

    match std::fs::write(sample_file, report) {
        Ok(()) => (
            strategy,
            "Captured".to_string(),
            Some(sample_file.to_string_lossy().to_string()),
            Some(Value::Object(diagnostics)),
        ),
        Err(err) => (
            strategy,
            "Failed".to_string(),
            None,
            Some(serde_json::json!({
                "writeError": err.to_string(),
                "diagnostics": diagnostics,
            })),
        ),
    }
}

#[cfg(target_os = "windows")]
fn capture_platform_stack(
    pid: u32,
    sample_file: &Path,
) -> (String, String, Option<String>, Option<Value>) {
    let strategy = "windows-fallback".to_string();
    let wall_now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let report = format!(
        "Windows Process Diagnostics for PID {pid}\nTimestamp: {wall_now}\nDiagnostics: Main thread event loop unresponsiveness detected\n"
    );

    match std::fs::write(sample_file, report) {
        Ok(()) => (
            strategy,
            "Captured".to_string(),
            Some(sample_file.to_string_lossy().to_string()),
            Some(serde_json::json!({
                "platform": "windows",
                "timestamp": wall_now,
            })),
        ),
        Err(err) => (
            strategy,
            "Failed".to_string(),
            None,
            Some(serde_json::json!({
                "platform": "windows",
                "writeError": err.to_string(),
            })),
        ),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn capture_platform_stack(
    pid: u32,
    sample_file: &Path,
) -> (String, String, Option<String>, Option<Value>) {
    let strategy = "portable-fallback".to_string();
    let report = format!("Generic Process Diagnostics for PID {pid}\n");

    match std::fs::write(sample_file, report) {
        Ok(()) => (
            strategy,
            "Captured".to_string(),
            Some(sample_file.to_string_lossy().to_string()),
            Some(serde_json::json!({ "platform": "generic" })),
        ),
        Err(err) => (
            strategy,
            "Failed".to_string(),
            None,
            Some(serde_json::json!({
                "platform": "generic",
                "writeError": err.to_string(),
            })),
        ),
    }
}

#[cfg(test)]
pub fn exercise_evidence_collector_seam(
    target_pid: u32,
    custom_dir: &Path,
    custom_duration_ms: u64,
) -> Result<HangEvidence, String> {
    let evidence = collect_hang_evidence(
        target_pid,
        env!("CARGO_PKG_VERSION"),
        env!("CARGO_PKG_VERSION"),
        custom_duration_ms,
        5000,
        Some(custom_dir),
    );

    if evidence.status == "Failed" {
        return Err(format!("Collection failed: {}", evidence.summary));
    }

    if let Some(ref meta_path) = evidence.metadata_path {
        if !Path::new(meta_path).exists() {
            return Err(format!("Metadata file was not created at {meta_path}"));
        }
    } else {
        return Err("No metadata path returned in evidence".to_string());
    }

    if let Some(ref sample_path) = evidence.sample_output_path {
        if !Path::new(sample_path).exists() {
            return Err(format!("Sample file was not created at {sample_path}"));
        }
    }

    Ok(evidence)
}

pub trait MainThreadDispatcher: Send + Sync + 'static {
    fn dispatch(&self, task: Box<dyn FnOnce() + Send>) -> Result<(), String>;
}

pub trait WatchdogClock: Send + Sync + 'static {
    fn now_monotonic(&self) -> Instant;
    fn now_system(&self) -> SystemTime;
}

pub trait EvidenceSink: Send + Sync + 'static {
    fn record_hang(&self, hang_duration_ms: u64, threshold_ms: u64, custom_dir: Option<&Path>);
    fn record_recovery(&self, wall_time_ms: f64, hang_duration_ms: u64);
}

pub struct ProductionClock;

impl WatchdogClock for ProductionClock {
    fn now_monotonic(&self) -> Instant {
        Instant::now()
    }
    fn now_system(&self) -> SystemTime {
        SystemTime::now()
    }
}

pub struct ProductionEvidenceSink {
    pid: u32,
    version: String,
    snapshot_tag: String,
    capture_in_flight: Arc<AtomicBool>,
}

impl ProductionEvidenceSink {
    pub fn new(pid: u32, version: String, snapshot_tag: String) -> Self {
        Self {
            pid,
            version,
            snapshot_tag,
            capture_in_flight: Arc::new(AtomicBool::new(false)),
        }
    }
}

struct CaptureGuard(Arc<AtomicBool>);

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl EvidenceSink for ProductionEvidenceSink {
    fn record_hang(&self, hang_duration_ms: u64, threshold_ms: u64, custom_dir: Option<&Path>) {
        if self
            .capture_in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            tracing::warn!(
                pid = self.pid,
                "Watchdog evidence capture already in progress; skipping concurrent capture"
            );
            return;
        }

        let pid = self.pid;
        let version = self.version.clone();
        let snapshot_tag = self.snapshot_tag.clone();
        let custom_dir_buf = custom_dir.map(|p| p.to_path_buf());
        let flag = Arc::clone(&self.capture_in_flight);

        let spawn_res = std::thread::Builder::new()
            .name("ferryx-watchdog-capture".to_string())
            .spawn(move || {
                let _guard = CaptureGuard(flag);
                collect_hang_evidence(
                    pid,
                    &version,
                    &snapshot_tag,
                    hang_duration_ms,
                    threshold_ms,
                    custom_dir_buf.as_deref(),
                );
            });

        if let Err(err) = spawn_res {
            self.capture_in_flight.store(false, Ordering::SeqCst);
            tracing::warn!(?err, pid, "Failed to spawn watchdog capture thread");
        }
    }

    fn record_recovery(&self, wall_time_ms: f64, hang_duration_ms: u64) {
        crate::debug::log_native_switch_debug(serde_json::json!({
            "event": "app.watchdog.recovered",
            "runId": "watchdog",
            "sequence": 0,
            "wallTimeMs": wall_time_ms,
            "details": {
                "pid": self.pid,
                "recoveredAfterMs": hang_duration_ms,
            }
        }));
    }
}

#[derive(Debug, Clone)]
pub struct WatchdogConfig {
    /// Heartbeat cadence while a window is visible and focused or recently active.
    pub heartbeat_interval: Duration,
    /// Heartbeat cadence while a window is visible but nobody has used it for
    /// `active_window`.
    pub idle_heartbeat_interval: Duration,
    /// How long after the last focus a visible window still counts as in use.
    pub active_window: Duration,
    pub hang_threshold: Duration,
    pub cooldown_interval: Duration,
    pub sleep_gap_tolerance: Duration,
    pub snapshot_tag: String,
    pub custom_report_dir: Option<PathBuf>,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_secs(1),
            idle_heartbeat_interval: Duration::from_secs(15),
            active_window: Duration::from_secs(60),
            hang_threshold: Duration::from_secs(5),
            cooldown_interval: Duration::from_secs(60),
            sleep_gap_tolerance: Duration::from_secs(3),
            snapshot_tag: DEFAULT_SNAPSHOT_TAG.to_string(),
            custom_report_dir: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogState {
    Healthy,
    Slow,
    Hung,
}

#[derive(Debug, Clone)]
pub struct PendingHeartbeat {
    pub seq: u64,
    pub dispatched_monotonic: Instant,
}

pub struct WatchdogEngine {
    pub config: WatchdogConfig,
    pub next_seq: u64,
    pub last_acked_seq: Arc<AtomicU64>,
    pub pending_heartbeat: Option<PendingHeartbeat>,
    pub last_tick_monotonic: Option<Instant>,
    pub last_capture_monotonic: Option<Instant>,
    pub state: WatchdogState,
    pub total_dispatches: u64,
}

impl WatchdogEngine {
    pub fn new(config: WatchdogConfig) -> Self {
        Self {
            config,
            next_seq: 1,
            last_acked_seq: Arc::new(AtomicU64::new(0)),
            pending_heartbeat: None,
            last_tick_monotonic: None,
            last_capture_monotonic: None,
            state: WatchdogState::Healthy,
            total_dispatches: 0,
        }
    }

    pub fn is_pending(&self) -> bool {
        self.pending_heartbeat.is_some()
    }

    pub fn current_state(&self) -> WatchdogState {
        self.state
    }

    pub fn tick<C: WatchdogClock, D: MainThreadDispatcher, S: EvidenceSink>(
        &mut self,
        clock: &C,
        dispatcher: &D,
        sink: &S,
    ) {
        self.tick_with_interval(self.config.heartbeat_interval, clock, dispatcher, sink);
    }

    /// One tick after waiting `interval`, the cadence the loop was on. A gap longer than
    /// that cadence plus the sleep tolerance is a system sleep, not a hang.
    pub fn tick_with_interval<C: WatchdogClock, D: MainThreadDispatcher, S: EvidenceSink>(
        &mut self,
        interval: Duration,
        clock: &C,
        dispatcher: &D,
        sink: &S,
    ) {
        let now_mono = clock.now_monotonic();
        let now_sys = clock.now_system();

        if let Some(last_tick_mono) = self.last_tick_monotonic {
            let elapsed_gap = now_mono.saturating_duration_since(last_tick_mono);
            let expected_max_gap = interval + self.config.sleep_gap_tolerance;
            if elapsed_gap > expected_max_gap {
                if let Some(ref mut pending) = self.pending_heartbeat {
                    let acked = self.last_acked_seq.load(Ordering::SeqCst);
                    if acked >= pending.seq {
                        self.pending_heartbeat = None;
                        self.state = WatchdogState::Healthy;
                    } else {
                        pending.dispatched_monotonic = now_mono;
                        self.state = WatchdogState::Healthy;
                    }
                } else {
                    self.state = WatchdogState::Healthy;
                }
                self.last_tick_monotonic = Some(now_mono);
                return;
            }
        }

        if let Some(pending) = &self.pending_heartbeat {
            let acked = self.last_acked_seq.load(Ordering::SeqCst);
            if acked >= pending.seq {
                let latency = now_mono.saturating_duration_since(pending.dispatched_monotonic);
                if self.state == WatchdogState::Hung {
                    let wall_ms = now_sys
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .map(|d| d.as_millis() as f64)
                        .unwrap_or(0.0);
                    sink.record_recovery(wall_ms, latency.as_millis() as u64);
                }
                self.state = WatchdogState::Healthy;
                self.pending_heartbeat = None;
            } else {
                let unacked_duration =
                    now_mono.saturating_duration_since(pending.dispatched_monotonic);
                if unacked_duration >= self.config.hang_threshold {
                    self.state = WatchdogState::Hung;
                    let in_cooldown = match self.last_capture_monotonic {
                        Some(last_cap) => {
                            now_mono.saturating_duration_since(last_cap)
                                < self.config.cooldown_interval
                        }
                        None => false,
                    };
                    if !in_cooldown {
                        self.last_capture_monotonic = Some(now_mono);
                        sink.record_hang(
                            unacked_duration.as_millis() as u64,
                            self.config.hang_threshold.as_millis() as u64,
                            self.config.custom_report_dir.as_deref(),
                        );
                    }
                } else if unacked_duration >= self.config.heartbeat_interval {
                    self.state = WatchdogState::Slow;
                }
                self.last_tick_monotonic = Some(now_mono);
                return;
            }
        }

        let seq = self.next_seq;
        self.next_seq += 1;
        let ack_target = Arc::clone(&self.last_acked_seq);
        let dispatch_res = dispatcher.dispatch(Box::new(move || {
            ack_target.store(seq, Ordering::SeqCst);
        }));

        if dispatch_res.is_ok() {
            self.total_dispatches += 1;
            self.pending_heartbeat = Some(PendingHeartbeat {
                seq,
                dispatched_monotonic: now_mono,
            });
        }
        self.last_tick_monotonic = Some(now_mono);
    }
}

/// What the watchdog knows about the app windows, refreshed on the main thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowPresence {
    /// At least one app window is shown and not minimized.
    pub visible: bool,
    /// An app window has keyboard focus.
    pub focused: bool,
    /// When an app window was last seen focused.
    pub last_active: Option<Instant>,
}

impl WindowPresence {
    /// Windows are coming up at boot: the full cadence runs until the first observation.
    pub fn at_start(now: Instant) -> Self {
        Self {
            visible: true,
            focused: false,
            last_active: Some(now),
        }
    }
}

/// The heartbeat cadence for `presence`: the full one while a window is visible and
/// focused or recently active, the idle one while it is visible but unused, none while
/// every window is hidden or minimized.
pub fn heartbeat_cadence(
    config: &WatchdogConfig,
    presence: &WindowPresence,
    now: Instant,
) -> Option<Duration> {
    if !presence.visible {
        return None;
    }
    let recently_active = presence
        .last_active
        .is_some_and(|at| now.saturating_duration_since(at) < config.active_window);
    Some(if presence.focused || recently_active {
        config.heartbeat_interval
    } else {
        config.idle_heartbeat_interval
    })
}

/// What the watchdog loop does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeartbeatWait {
    /// Every app window is hidden or minimized: sleep until the presence changes.
    Park,
    /// Sleep this long, then decide again.
    For(Duration),
    /// The cadence is due: tick now, with this as the cadence that elapsed.
    Tick(Duration),
}

pub fn next_heartbeat_wait(
    config: &WatchdogConfig,
    presence: &WindowPresence,
    last_tick: Instant,
    now: Instant,
) -> HeartbeatWait {
    let Some(interval) = heartbeat_cadence(config, presence, now) else {
        return HeartbeatWait::Park;
    };
    let due = last_tick + interval;
    if now >= due {
        HeartbeatWait::Tick(interval)
    } else {
        HeartbeatWait::For(due - now)
    }
}

pub struct WatchdogShutdown {
    stopped: Mutex<bool>,
    condvar: Condvar,
    presence: Mutex<WindowPresence>,
}

impl WatchdogShutdown {
    pub fn new(now: Instant) -> Self {
        Self {
            stopped: Mutex::new(false),
            condvar: Condvar::new(),
            presence: Mutex::new(WindowPresence::at_start(now)),
        }
    }

    pub fn stop(&self) {
        let mut guard = self.stopped.lock().unwrap();
        *guard = true;
        self.condvar.notify_all();
    }

    pub fn is_stopped(&self) -> bool {
        *self.stopped.lock().unwrap()
    }

    /// Records the windows' state and wakes the loop when its cadence may have changed.
    /// Never holds `presence` while taking `stopped`: the loop takes them the other way.
    pub fn update_presence(&self, visible: bool, focused: bool, now: Instant) {
        let changed = {
            let mut presence = self.presence.lock().unwrap();
            // Focus lost now still means it was in use until now.
            if focused || presence.focused {
                presence.last_active = Some(now);
            }
            let changed = presence.visible != visible || presence.focused != focused;
            presence.visible = visible;
            presence.focused = focused;
            changed
        };
        if changed {
            let _guard = self.stopped.lock().unwrap();
            self.condvar.notify_all();
        }
    }
}

/// Paces heartbeats by window presence until stopped. Presence changes only reschedule
/// the next tick, so a burst of window events (a resize drag) never adds heartbeats.
pub fn run_heartbeat_loop<C: WatchdogClock, D: MainThreadDispatcher, S: EvidenceSink>(
    shared: &WatchdogShutdown,
    engine: &mut WatchdogEngine,
    clock: &C,
    dispatcher: &D,
    sink: &S,
) {
    let mut last_tick = Instant::now();
    // The cadence the previous tick was scheduled on. A switch to a shorter one (focus
    // came back) may follow a longer wait; that wait is not a system sleep. `None` after
    // a park: the hidden stretch was not monitored, so it does count as a gap.
    let mut previous_cadence = Some(engine.config.heartbeat_interval);
    let mut guard = shared.stopped.lock().unwrap();
    while !*guard {
        let presence = *shared.presence.lock().unwrap();
        match next_heartbeat_wait(&engine.config, &presence, last_tick, Instant::now()) {
            HeartbeatWait::Park => {
                previous_cadence = None;
                guard = shared.condvar.wait(guard).unwrap();
            }
            HeartbeatWait::For(wait) => {
                guard = shared.condvar.wait_timeout(guard, wait).unwrap().0;
            }
            HeartbeatWait::Tick(interval) => {
                drop(guard);
                let waited = previous_cadence.map_or(interval, |previous| previous.max(interval));
                engine.tick_with_interval(waited, clock, dispatcher, sink);
                previous_cadence = Some(interval);
                last_tick = Instant::now();
                guard = shared.stopped.lock().unwrap();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockClock {
        now: Arc<Mutex<(Instant, SystemTime)>>,
    }

    impl MockClock {
        fn new() -> Self {
            Self {
                now: Arc::new(Mutex::new((Instant::now(), SystemTime::now()))),
            }
        }

        fn advance(&self, duration: Duration) {
            let mut guard = self.now.lock().unwrap();
            guard.0 += duration;
            guard.1 += duration;
        }
    }

    impl WatchdogClock for MockClock {
        fn now_monotonic(&self) -> Instant {
            self.now.lock().unwrap().0
        }

        fn now_system(&self) -> SystemTime {
            self.now.lock().unwrap().1
        }
    }

    type DispatchCallbacks = Arc<Mutex<Vec<Box<dyn FnOnce() + Send>>>>;

    struct MockDispatcher {
        callbacks: DispatchCallbacks,
        total_dispatched: Arc<AtomicU64>,
    }

    impl MockDispatcher {
        fn new() -> Self {
            Self {
                callbacks: Arc::new(Mutex::new(Vec::new())),
                total_dispatched: Arc::new(AtomicU64::new(0)),
            }
        }

        fn drain(&self) {
            let mut list = self.callbacks.lock().unwrap();
            for cb in list.drain(..) {
                cb();
            }
        }

        fn pending_count(&self) -> usize {
            self.callbacks.lock().unwrap().len()
        }

        fn total_count(&self) -> u64 {
            self.total_dispatched.load(Ordering::SeqCst)
        }
    }

    impl MainThreadDispatcher for MockDispatcher {
        fn dispatch(&self, task: Box<dyn FnOnce() + Send>) -> Result<(), String> {
            self.total_dispatched.fetch_add(1, Ordering::SeqCst);
            self.callbacks.lock().unwrap().push(task);
            Ok(())
        }
    }

    struct MockSink {
        hangs: Arc<Mutex<Vec<(u64, u64)>>>,
        recoveries: Arc<Mutex<Vec<(f64, u64)>>>,
    }

    impl MockSink {
        fn new() -> Self {
            Self {
                hangs: Arc::new(Mutex::new(Vec::new())),
                recoveries: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn hang_count(&self) -> usize {
            self.hangs.lock().unwrap().len()
        }

        fn recovery_count(&self) -> usize {
            self.recoveries.lock().unwrap().len()
        }
    }

    impl EvidenceSink for MockSink {
        fn record_hang(
            &self,
            hang_duration_ms: u64,
            threshold_ms: u64,
            _custom_dir: Option<&Path>,
        ) {
            self.hangs
                .lock()
                .unwrap()
                .push((hang_duration_ms, threshold_ms));
        }

        fn record_recovery(&self, wall_time_ms: f64, hang_duration_ms: u64) {
            self.recoveries
                .lock()
                .unwrap()
                .push((wall_time_ms, hang_duration_ms));
        }
    }

    #[test]
    fn test_healthy_loop_acknowledges_heartbeats() {
        let clock = MockClock::new();
        let dispatcher = MockDispatcher::new();
        let sink = MockSink::new();
        let mut engine = WatchdogEngine::new(WatchdogConfig::default());

        assert_eq!(engine.current_state(), WatchdogState::Healthy);
        assert!(!engine.is_pending());

        engine.tick(&clock, &dispatcher, &sink);
        assert_eq!(dispatcher.total_count(), 1);
        assert_eq!(dispatcher.pending_count(), 1);
        assert!(engine.is_pending());

        dispatcher.drain();
        assert_eq!(dispatcher.pending_count(), 0);

        clock.advance(Duration::from_secs(1));
        engine.tick(&clock, &dispatcher, &sink);

        assert_eq!(engine.current_state(), WatchdogState::Healthy);
        assert_eq!(dispatcher.total_count(), 2);
        assert_eq!(sink.hang_count(), 0);
    }

    #[test]
    fn test_at_most_one_pending_heartbeat_enforced_when_hung() {
        let clock = MockClock::new();
        let dispatcher = MockDispatcher::new();
        let sink = MockSink::new();
        let config = WatchdogConfig {
            hang_threshold: Duration::from_secs(5),
            cooldown_interval: Duration::from_secs(60),
            ..WatchdogConfig::default()
        };
        let mut engine = WatchdogEngine::new(config);

        engine.tick(&clock, &dispatcher, &sink);
        assert_eq!(dispatcher.total_count(), 1);
        assert_eq!(dispatcher.pending_count(), 1);

        for i in 1..=4 {
            clock.advance(Duration::from_secs(1));
            engine.tick(&clock, &dispatcher, &sink);
            assert_eq!(dispatcher.total_count(), 1);
            assert_eq!(dispatcher.pending_count(), 1);
            if i >= 1 {
                assert_eq!(engine.current_state(), WatchdogState::Slow);
            }
            assert_eq!(sink.hang_count(), 0);
        }

        clock.advance(Duration::from_secs(1));
        engine.tick(&clock, &dispatcher, &sink);

        assert_eq!(dispatcher.total_count(), 1);
        assert_eq!(dispatcher.pending_count(), 1);
        assert_eq!(engine.current_state(), WatchdogState::Hung);
        assert_eq!(sink.hang_count(), 1);
        let (hang_dur, thresh) = sink.hangs.lock().unwrap()[0];
        assert_eq!(thresh, 5000);
        assert!(hang_dur >= 5000);
    }

    #[test]
    fn test_repeated_sleep_gaps_preserves_pending_seq_and_keeps_queue_length_one() {
        let clock = MockClock::new();
        let dispatcher = MockDispatcher::new();
        let sink = MockSink::new();
        let config = WatchdogConfig {
            heartbeat_interval: Duration::from_secs(1),
            sleep_gap_tolerance: Duration::from_secs(3),
            hang_threshold: Duration::from_secs(5),
            ..WatchdogConfig::default()
        };
        let mut engine = WatchdogEngine::new(config);

        engine.tick(&clock, &dispatcher, &sink);
        assert_eq!(dispatcher.total_count(), 1);
        assert_eq!(dispatcher.pending_count(), 1);

        clock.advance(Duration::from_secs(20));
        engine.tick(&clock, &dispatcher, &sink);
        assert_eq!(dispatcher.total_count(), 1);
        assert_eq!(dispatcher.pending_count(), 1);
        assert_eq!(sink.hang_count(), 0);
        assert_eq!(engine.current_state(), WatchdogState::Healthy);
        assert!(engine.is_pending());

        clock.advance(Duration::from_secs(45));
        engine.tick(&clock, &dispatcher, &sink);
        assert_eq!(dispatcher.total_count(), 1);
        assert_eq!(dispatcher.pending_count(), 1);
        assert_eq!(sink.hang_count(), 0);
        assert_eq!(engine.current_state(), WatchdogState::Healthy);
        assert!(engine.is_pending());

        clock.advance(Duration::from_secs(15));
        engine.tick(&clock, &dispatcher, &sink);
        assert_eq!(dispatcher.total_count(), 1);
        assert_eq!(dispatcher.pending_count(), 1);
        assert_eq!(sink.hang_count(), 0);
        assert_eq!(engine.current_state(), WatchdogState::Healthy);
        assert!(engine.is_pending());

        for _ in 0..5 {
            clock.advance(Duration::from_secs(1));
            engine.tick(&clock, &dispatcher, &sink);
        }
        assert_eq!(dispatcher.total_count(), 1);
        assert_eq!(dispatcher.pending_count(), 1);
        assert_eq!(engine.current_state(), WatchdogState::Hung);
        assert_eq!(sink.hang_count(), 1);
    }

    #[test]
    fn test_cooldown_prevents_repeated_capture_during_continuous_hang() {
        let clock = MockClock::new();
        let dispatcher = MockDispatcher::new();
        let sink = MockSink::new();
        let config = WatchdogConfig {
            hang_threshold: Duration::from_secs(5),
            cooldown_interval: Duration::from_secs(60),
            ..WatchdogConfig::default()
        };
        let mut engine = WatchdogEngine::new(config);

        engine.tick(&clock, &dispatcher, &sink);

        for _ in 0..5 {
            clock.advance(Duration::from_secs(1));
            engine.tick(&clock, &dispatcher, &sink);
        }
        assert_eq!(sink.hang_count(), 1);

        for _ in 0..59 {
            clock.advance(Duration::from_secs(1));
            engine.tick(&clock, &dispatcher, &sink);
            assert_eq!(sink.hang_count(), 1);
            assert_eq!(dispatcher.total_count(), 1);
        }

        clock.advance(Duration::from_secs(1));
        engine.tick(&clock, &dispatcher, &sink);
        assert_eq!(sink.hang_count(), 2);
        assert_eq!(dispatcher.total_count(), 1);
    }

    #[test]
    fn test_recovery_after_hang() {
        let clock = MockClock::new();
        let dispatcher = MockDispatcher::new();
        let sink = MockSink::new();
        let config = WatchdogConfig {
            hang_threshold: Duration::from_secs(5),
            ..WatchdogConfig::default()
        };
        let mut engine = WatchdogEngine::new(config);

        engine.tick(&clock, &dispatcher, &sink);
        for _ in 0..5 {
            clock.advance(Duration::from_secs(1));
            engine.tick(&clock, &dispatcher, &sink);
        }
        assert_eq!(engine.current_state(), WatchdogState::Hung);

        dispatcher.drain();
        clock.advance(Duration::from_secs(1));
        engine.tick(&clock, &dispatcher, &sink);

        assert_eq!(engine.current_state(), WatchdogState::Healthy);
        assert_eq!(sink.recovery_count(), 1);
        let (_, rec_dur) = sink.recoveries.lock().unwrap()[0];
        assert!(rec_dur >= 5000);
    }

    #[test]
    fn test_condvar_interruptible_shutdown() {
        let shutdown = Arc::new(WatchdogShutdown::new(Instant::now()));

        let thread_shutdown = Arc::clone(&shutdown);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();

        let thread = std::thread::spawn(move || {
            let guard = thread_shutdown.stopped.lock().unwrap();
            ready_tx.send(()).unwrap();
            let (guard, _) = thread_shutdown
                .condvar
                .wait_timeout(guard, Duration::from_secs(60))
                .unwrap();
            let was_stopped = *guard;
            let _ = done_tx.send(was_stopped);
        });

        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!shutdown.is_stopped());
        shutdown.stop();
        assert!(shutdown.is_stopped());

        let received = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("thread woke up immediately via condvar interrupt");
        assert!(received);
        thread.join().expect("thread joined cleanly");
    }

    #[test]
    fn test_evidence_collector_isolated_seam() {
        let temp_dir = tempfile::tempdir().expect("created temp dir");
        let current_pid = std::process::id();

        let res = exercise_evidence_collector_seam(current_pid, temp_dir.path(), 6200);
        assert!(
            res.is_ok(),
            "Collector seam must succeed without hanging: {res:?}"
        );
        let evidence = res.unwrap();

        assert_eq!(evidence.pid, current_pid);
        assert_eq!(evidence.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(evidence.snapshot_tag, env!("CARGO_PKG_VERSION"));
        assert_eq!(evidence.hang_duration_ms, 6200);
        assert_eq!(evidence.threshold_ms, 5000);

        let meta_path = evidence.metadata_path.expect("metadata path present");
        assert!(Path::new(&meta_path).exists(), "Metadata file must exist");

        let meta_raw = std::fs::read_to_string(&meta_path).expect("read metadata json");
        let parsed: serde_json::Value =
            serde_json::from_str(&meta_raw).expect("parsed metadata json");

        assert_eq!(parsed["pid"].as_u64().unwrap(), current_pid as u64);
        assert_eq!(parsed["hangDurationMs"].as_u64().unwrap(), 6200);
        assert_eq!(
            parsed["snapshotTag"].as_str().unwrap(),
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(
            parsed["metadataPath"]
                .as_str()
                .expect("metadataPath not null in on-disk json"),
            meta_path
        );

        let sample_path = evidence.sample_output_path.expect("sample path present");
        assert!(Path::new(&sample_path).exists(), "Sample file must exist");
    }

    #[test]
    fn test_evidence_collector_fails_truthfully_on_invalid_dir() {
        let temp_file = tempfile::NamedTempFile::new().expect("created temp file");
        let invalid_dir = temp_file.path().join("impossible_sub");
        let current_pid = std::process::id();

        let res = exercise_evidence_collector_seam(current_pid, &invalid_dir, 6200);
        assert!(
            res.is_err(),
            "Collector seam must return Err when writing fails"
        );
    }

    #[test]
    fn test_single_capture_in_flight_guard() {
        let sink = ProductionEvidenceSink::new(
            std::process::id(),
            env!("CARGO_PKG_VERSION").to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
        );

        assert!(!sink.capture_in_flight.load(Ordering::SeqCst));

        sink.capture_in_flight.store(true, Ordering::SeqCst);
        sink.record_hang(6000, 5000, None);

        assert!(sink.capture_in_flight.load(Ordering::SeqCst));
        sink.capture_in_flight.store(false, Ordering::SeqCst);
        assert!(!sink.capture_in_flight.load(Ordering::SeqCst));
    }

    fn presence(visible: bool, focused: bool, last_active: Option<Instant>) -> WindowPresence {
        WindowPresence {
            visible,
            focused,
            last_active,
        }
    }

    #[test]
    fn test_heartbeat_cadence_follows_window_presence() {
        let config = WatchdogConfig::default();
        let now = Instant::now();
        let active = Some(config.heartbeat_interval);
        let idle = Some(config.idle_heartbeat_interval);

        assert_eq!(
            heartbeat_cadence(&config, &presence(true, true, None), now),
            active
        );
        let recent = now - Duration::from_secs(30);
        assert_eq!(
            heartbeat_cadence(&config, &presence(true, false, Some(recent)), now),
            active
        );
        let stale = now - Duration::from_secs(61);
        assert_eq!(
            heartbeat_cadence(&config, &presence(true, false, Some(stale)), now),
            idle
        );
        assert_eq!(
            heartbeat_cadence(&config, &presence(true, false, None), now),
            idle
        );
        assert_eq!(
            heartbeat_cadence(&config, &presence(false, true, Some(now)), now),
            None
        );
        assert_eq!(config.heartbeat_interval, Duration::from_secs(1));
        assert_eq!(config.idle_heartbeat_interval, Duration::from_secs(15));
        assert_eq!(config.hang_threshold, Duration::from_secs(5));
    }

    #[test]
    fn test_next_heartbeat_wait_parks_waits_and_ticks() {
        let config = WatchdogConfig::default();
        let now = Instant::now();
        let focused = presence(true, true, Some(now));
        let last_tick = now - Duration::from_millis(400);

        assert_eq!(
            next_heartbeat_wait(&config, &presence(false, false, None), last_tick, now),
            HeartbeatWait::Park
        );
        assert_eq!(
            next_heartbeat_wait(&config, &focused, last_tick, now),
            HeartbeatWait::For(Duration::from_millis(600))
        );
        assert_eq!(
            next_heartbeat_wait(&config, &focused, now - Duration::from_secs(1), now),
            HeartbeatWait::Tick(Duration::from_secs(1))
        );
        let idle = presence(true, false, None);
        assert_eq!(
            next_heartbeat_wait(&config, &idle, now - Duration::from_secs(1), now),
            HeartbeatWait::For(Duration::from_secs(14))
        );
        assert_eq!(
            next_heartbeat_wait(&config, &idle, now - Duration::from_secs(15), now),
            HeartbeatWait::Tick(Duration::from_secs(15))
        );
    }

    #[test]
    fn test_idle_cadence_still_reports_a_hang_instead_of_a_sleep_gap() {
        let clock = MockClock::new();
        let dispatcher = MockDispatcher::new();
        let sink = MockSink::new();
        let config = WatchdogConfig::default();
        let idle = config.idle_heartbeat_interval;
        let mut engine = WatchdogEngine::new(config);

        engine.tick_with_interval(idle, &clock, &dispatcher, &sink);
        assert_eq!(dispatcher.total_count(), 1);

        // The main thread never answered across one idle period.
        clock.advance(idle);
        engine.tick_with_interval(idle, &clock, &dispatcher, &sink);
        assert_eq!(engine.current_state(), WatchdogState::Hung);
        assert_eq!(sink.hang_count(), 1);
        assert_eq!(dispatcher.total_count(), 1);
    }

    #[test]
    fn test_focus_loss_keeps_the_window_recently_active() {
        let shared = WatchdogShutdown {
            stopped: Mutex::new(false),
            condvar: Condvar::new(),
            presence: Mutex::new(presence(true, true, None)),
        };
        let lost_at = Instant::now();
        shared.update_presence(true, false, lost_at);
        let observed = *shared.presence.lock().unwrap();
        assert_eq!(observed, presence(true, false, Some(lost_at)));
        let config = WatchdogConfig::default();
        assert_eq!(
            heartbeat_cadence(&config, &observed, lost_at + Duration::from_secs(59)),
            Some(config.heartbeat_interval)
        );
        assert_eq!(
            heartbeat_cadence(&config, &observed, lost_at + Duration::from_secs(60)),
            Some(config.idle_heartbeat_interval)
        );
    }

    struct SignalingDispatcher(Mutex<std::sync::mpsc::Sender<()>>);

    impl MainThreadDispatcher for SignalingDispatcher {
        fn dispatch(&self, task: Box<dyn FnOnce() + Send>) -> Result<(), String> {
            task();
            let _ = self.0.lock().unwrap().send(());
            Ok(())
        }
    }

    #[test]
    fn test_parked_loop_resumes_heartbeats_when_a_window_shows() {
        let shared = Arc::new(WatchdogShutdown {
            stopped: Mutex::new(false),
            condvar: Condvar::new(),
            presence: Mutex::new(presence(false, false, None)),
        });
        let (dispatched_tx, dispatched_rx) = std::sync::mpsc::channel();
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::spawn(move || {
            // The first tick still waits one cadence after the loop starts. At the default 1 s that
            // wait plus thread scheduling under a loaded full-suite run outlasted the old 10 s bound,
            // so the cadence is 1 ms here: what remains to wait for is the wake itself.
            let mut engine = WatchdogEngine::new(WatchdogConfig {
                heartbeat_interval: Duration::from_millis(1),
                ..WatchdogConfig::default()
            });
            let dispatcher = SignalingDispatcher(Mutex::new(dispatched_tx));
            run_heartbeat_loop(
                &thread_shared,
                &mut engine,
                &ProductionClock,
                &dispatcher,
                &MockSink::new(),
            );
        });

        // Hidden at start: the loop parks with no deadline, so only this wakes it. The bound only
        // caps a broken wake; a working one answers within the 1 ms cadence plus scheduling.
        shared.update_presence(true, true, Instant::now());
        dispatched_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("a shown, focused window resumes heartbeats");

        shared.stop();
        thread.join().expect("loop exits on stop");
    }
}
