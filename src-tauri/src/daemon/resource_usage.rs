//! Host and per-session resource sampling owned by the daemon.
//!
//! The daemon — never the GUI — reads these numbers, because the daemon owns every PTY and is
//! the only process that can name a session's process tree. Sampling is on demand: the server
//! calls [`ResourceSampler::sample`] while answering a `ResourceUsage` request, so an idle
//! daemon spends nothing on telemetry and no background task can outlive its readers.
//!
//! Every reading is a direct system call or `/proc` read; sampling never spawns a process. The
//! arithmetic on those readings lives in pure functions, so the rules for all three targets are
//! unit-tested from any host even though only one target can be built at a time. A metric this
//! host cannot read is reported as `None` and named in [`HostResourceSnapshot::unavailable`] — the sampler never substitutes a plausible number for
//! a missing one.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Maximum number of host-wide processes returned in one snapshot.
pub const MAX_REPORTED_PROCESSES: usize = 1000;

/// Two CPU counter readings closer together than this are differenced over too short an interval
/// to be meaningful, so the previous utilization is reported instead of counter noise.
const MIN_CPU_DELTA: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessResourceInfo {
    pub pid: u32,
    pub parent_pid: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    pub cpu_percent: Option<f32>,
    pub resident_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub protected: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessListSnapshot {
    pub sampled_at_ms: u64,
    pub platform: String,
    pub total_count: u32,
    pub truncated: bool,
    pub processes: Vec<ProcessResourceInfo>,
    #[serde(default)]
    pub unavailable: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KillProcessError {
    #[error("Invalid process id {pid}")]
    InvalidPid { pid: u32 },
    #[error("Process {pid} is protected: {reason}")]
    Protected { pid: u32, reason: &'static str },
    #[error("Process {pid} is no longer running")]
    NotFound { pid: u32 },
    #[error("Process {pid} identity changed since it was sampled")]
    IdentityMismatch { pid: u32 },
    #[error("Permission denied to terminate process {pid}")]
    PermissionDenied { pid: u32 },
    #[error("Failed to terminate process {pid}: {message}")]
    Io { pid: u32, message: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionProbe {
    pub session_id: String,
    pub pid: Option<u32>,
    pub worktree_path: Option<String>,
}

/// Maximum number of processes reported per session tree or in the host-wide top list.
const MAX_SESSION_PROCESSES: usize = 12;
const MAX_TOP_PROCESSES: usize = 12;
const MAX_HOST_ADDRESSES: usize = 8;

/// One process's resource reading, carrying only its sanitized executable name (never a full
/// command line or filesystem path).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessResourceUsage {
    pub pid: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident_bytes: Option<u64>,
}

/// Every field is optional: a session whose process exited between the listing and the
/// aggregation, or a platform that cannot report one of these, reports `None` rather than `0`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionResourceUsage {
    pub session_id: String,
    pub pid: Option<u32>,
    pub worktree_path: Option<String>,
    /// Summed over the session's process tree, as a share of one core.
    pub cpu_percent: Option<f32>,
    pub resident_bytes: Option<u64>,
    pub process_count: Option<u32>,
    /// Primary running process in this session's tree (prefers active non-shell descendants
    /// over shell wrappers, falling back to the root process). Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_name: Option<String>,
    /// Top processes inside this session's process tree, ordered by cost. Additive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub processes: Vec<ProcessResourceUsage>,
}

/// The operating system's own verdict on memory pressure, normalized across platforms:
/// macOS `kern.memorystatus_vm_pressure_level`, Linux PSI `some avg10`, Windows
/// `dwMemoryLoad`. A host that cannot say reports `None`, never `Nominal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryPressureLevel {
    Nominal,
    Warning,
    Critical,
}

/// Name pushed into [`HostResourceSnapshot::unavailable`] when the OS supplies no pressure level.
pub const MEMORY_PRESSURE_UNAVAILABLE: &str = "memory_pressure";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostResourceSnapshot {
    pub sampled_at_ms: u64,
    pub platform: String,
    pub cpu_count: u32,
    /// Share of the whole machine's CPU, `0.0..=1.0`, differenced from two counter readings
    /// (the first sample takes its own baseline): `None` when the host has no CPU counters.
    pub cpu_utilization: Option<f32>,
    /// Idle share of the whole machine's CPU, `0.0..=1.0`: the complement of
    /// `cpu_utilization`, and `None` exactly when it is. Additive (`resourcePressureV1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_idle_ratio: Option<f64>,
    /// Informational only: placement never gates on it.
    pub load_average_1m: Option<f32>,
    /// Additive (`resourcePressureV1`); `None` is named `memory_pressure` in `unavailable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_pressure: Option<MemoryPressureLevel>,
    pub memory_total_bytes: Option<u64>,
    pub memory_used_bytes: Option<u64>,
    pub swap_total_bytes: Option<u64>,
    pub swap_used_bytes: Option<u64>,
    pub uptime_seconds: Option<u64>,
    pub disk_total_bytes: Option<u64>,
    pub disk_free_bytes: Option<u64>,
    pub process_count: Option<u32>,
    pub sessions: Vec<SessionResourceUsage>,
    /// Top named processes across the host, ordered by cost. Empty on host-only placement
    /// samples (`sample_host`) and older daemons. Additive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_processes: Vec<ProcessResourceUsage>,
    /// Private/Tailscale IP addresses currently held by this host (tailnet first, then RFC 1918
    /// LAN; never loopback, link-local, or public). Lets a client match SSH host aliases to this
    /// paired or local machine even in relay mode. Additive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_addresses: Vec<String>,
    /// This host's system hostname (`gethostname` / `COMPUTERNAME`), sanitized. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_name: Option<String>,
    /// Metric names this host could not read, so a UI can say which gap it is showing instead
    /// of rendering a missing number as zero. Empty when every field above is populated.
    pub unavailable: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuCounters {
    pub total: u64,
    pub idle: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryReading {
    pub total_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
    pub swap_total_bytes: Option<u64>,
    pub swap_used_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProcessRow {
    pub pid: u32,
    pub parent: u32,
    pub name: String,
    pub started_at: Option<u64>,
    pub resident_bytes: u64,
    /// Share of one core. The platform fills in the lifetime average; the sampler replaces it
    /// with the rate since its previous sample when `cpu_time_ns` lets it.
    pub cpu_percent: f32,
    /// Cumulative CPU time, where the platform can read it.
    pub cpu_time_ns: Option<u64>,
    /// False when the kernel refused per-process memory/CPU inspection (e.g. another user's process).
    pub metrics_readable: bool,
}

/// One platform's whole reading. `process_cpu` exists because Windows reports no per-process
/// CPU at all.
struct PlatformReading {
    counters: Option<CpuCounters>,
    memory: MemoryReading,
    memory_pressure: Option<MemoryPressureLevel>,
    load_average_1m: Option<f32>,
    uptime_seconds: Option<u64>,
    disk: (Option<u64>, Option<u64>),
    processes: Option<Vec<ProcessRow>>,
    process_cpu: bool,
}

#[derive(Debug, Clone, Default)]
struct SampleState {
    counters: Option<CpuCounters>,
    utilization: Option<f32>,
    sampled_at: Option<Instant>,
    /// Per pid: `(started_at, cpu_time_ns, cpu_percent)` from the sample at `processes_sampled_at`.
    process_cpu_baseline: HashMap<u32, (Option<u64>, u64, f32)>,
    processes_sampled_at: Option<Instant>,
}

#[derive(Default)]
pub struct ResourceSampler {
    state: Mutex<SampleState>,
}

impl ResourceSampler {
    pub fn new() -> Self {
        Self::default()
    }

    /// `disk_path` is the volume whose free space matters (the runtime dir). Blocking: the
    /// system calls and file reads happen on the caller's thread, and the first sample waits
    /// [`MIN_CPU_DELTA`], so the daemon answers this from a blocking task rather than an
    /// executor worker.
    pub fn sample(&self, probes: &[SessionProbe], disk_path: &Path) -> HostResourceSnapshot {
        self.prime_cpu_counters();
        let mut snapshot = self.sample_reading(probes, platform::read(disk_path, true));
        snapshot.host_addresses = collect_host_addresses();
        snapshot.host_name = local_host_name();
        snapshot
    }

    /// The host-wide figures only (CPU, memory, pressure, disk): the process table is not
    /// read, so `processCount` is named unavailable and `sessions` is empty. Placement and the
    /// lane admission gate read this; blocking exactly as [`Self::sample`].
    pub fn sample_host(&self, disk_path: &Path) -> HostResourceSnapshot {
        self.prime_cpu_counters();
        self.sample_reading(&[], platform::read(disk_path, false))
    }

    /// On-demand process table sample (either all host processes or one session's subtree).
    /// Never sleeps [`MIN_CPU_DELTA`]; CPU rates reuse the shared delta baseline.
    pub fn sample_processes(
        &self,
        probes: &[SessionProbe],
        session_filter: Option<&str>,
        extra_protected_pids: &[u32],
    ) -> ProcessListSnapshot {
        let (rows, process_cpu) = platform::read_processes();
        self.sample_processes_from(
            probes,
            session_filter,
            extra_protected_pids,
            rows,
            process_cpu,
            std::process::id(),
            cfg!(windows),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn sample_processes_from(
        &self,
        probes: &[SessionProbe],
        session_filter: Option<&str>,
        extra_protected_pids: &[u32],
        mut rows: Option<Vec<ProcessRow>>,
        process_cpu: bool,
        daemon_pid: u32,
        is_windows: bool,
    ) -> ProcessListSnapshot {
        let now = Instant::now();
        let mut unavailable = Vec::new();
        if !process_cpu {
            unavailable.push("processCpuPercent".to_string());
        }
        let Some(rows) = rows.as_mut() else {
            unavailable.push("processTable".to_string());
            return ProcessListSnapshot {
                sampled_at_ms: wall_time_ms(),
                platform: std::env::consts::OS.to_string(),
                total_count: 0,
                truncated: false,
                processes: Vec::new(),
                unavailable,
            };
        };
        if process_cpu {
            apply_process_cpu_deltas(&mut self.state.lock(), rows, now);
        }
        let session_by_pid = attribute_sessions(probes, rows);
        let mut list: Vec<ProcessResourceInfo> = rows
            .iter()
            .filter_map(|row| {
                let session_id = session_by_pid.get(&row.pid).cloned();
                if let Some(target_session) = session_filter {
                    if session_id.as_deref() != Some(target_session) {
                        return None;
                    }
                }
                let name = if row.name.is_empty() {
                    format!("pid-{}", row.pid)
                } else {
                    row.name.clone()
                };
                Some(ProcessResourceInfo {
                    pid: row.pid,
                    parent_pid: row.parent,
                    name,
                    started_at: row.started_at,
                    cpu_percent: (process_cpu && row.metrics_readable)
                        .then_some(finite_cpu(row.cpu_percent)),
                    resident_bytes: row.metrics_readable.then_some(row.resident_bytes),
                    session_id,
                    protected: is_protected_pid_for_platform(
                        row.pid,
                        daemon_pid,
                        extra_protected_pids,
                        is_windows,
                    )
                    .is_some(),
                })
            })
            .collect();
        let total_count = list.len() as u32;
        let truncated = truncate_process_list(&mut list, MAX_REPORTED_PROCESSES);
        ProcessListSnapshot {
            sampled_at_ms: wall_time_ms(),
            platform: std::env::consts::OS.to_string(),
            total_count,
            truncated,
            processes: list,
            unavailable,
        }
    }

    /// One counter reading is not a utilization, so the first sample takes a baseline and waits
    /// for a second reading instead of answering without a CPU figure.
    fn prime_cpu_counters(&self) {
        if self.state.lock().counters.is_some() {
            return;
        }
        let Some(counters) = platform::cpu_counters() else {
            return;
        };
        {
            let mut state = self.state.lock();
            state.counters = Some(counters);
            state.sampled_at = Some(Instant::now());
        }
        std::thread::sleep(MIN_CPU_DELTA);
    }

    fn sample_reading(
        &self,
        probes: &[SessionProbe],
        reading: PlatformReading,
    ) -> HostResourceSnapshot {
        let mut unavailable = Vec::new();
        let now = Instant::now();
        let utilization = {
            let mut state = self.state.lock();
            let value = match (state.counters, reading.counters) {
                (Some(previous), Some(current)) => {
                    let elapsed = now.duration_since(state.sampled_at.unwrap_or(now));
                    if elapsed >= MIN_CPU_DELTA {
                        utilization_from_counters(previous, current, elapsed)
                    } else {
                        state.utilization
                    }
                }
                _ => None,
            };
            if reading.counters.is_some() {
                state.counters = reading.counters;
                state.sampled_at = Some(now);
                state.utilization = value;
            }
            value
        };
        let mut processes = reading.processes;
        if let (true, Some(rows)) = (reading.process_cpu, processes.as_mut()) {
            apply_process_cpu_deltas(&mut self.state.lock(), rows, now);
        }
        if utilization.is_none() {
            unavailable.push("cpuUtilization".to_string());
        }

        let memory = reading.memory;
        for (name, missing) in [
            ("memoryTotalBytes", memory.total_bytes.is_none()),
            ("memoryUsedBytes", memory.used_bytes.is_none()),
            ("swapTotalBytes", memory.swap_total_bytes.is_none()),
            ("swapUsedBytes", memory.swap_used_bytes.is_none()),
        ] {
            if missing {
                unavailable.push(name.to_string());
            }
        }

        // Never substituted: a host whose OS cannot report pressure is a gap, not `Nominal`.
        if reading.memory_pressure.is_none() {
            unavailable.push(MEMORY_PRESSURE_UNAVAILABLE.to_string());
        }

        if reading.load_average_1m.is_none() {
            unavailable.push("loadAverage1m".to_string());
        }
        if reading.uptime_seconds.is_none() {
            unavailable.push("uptimeSeconds".to_string());
        }

        let (disk_total_bytes, disk_free_bytes) = reading.disk;
        if disk_total_bytes.is_none() || disk_free_bytes.is_none() {
            unavailable.push("disk".to_string());
        }

        let process_count = processes.as_ref().map(|rows| rows.len() as u32);
        if process_count.is_none() {
            unavailable.push("processCount".to_string());
        }
        if !reading.process_cpu {
            unavailable.push("sessionCpuPercent".to_string());
        }
        let (sessions, top_processes) = match processes {
            Some(rows) => {
                let children = children_index(&rows);
                let by_pid = pid_index(&rows);
                let sessions = probes
                    .iter()
                    .map(|probe| {
                        session_usage_with_index(
                            probe,
                            &rows,
                            &children,
                            &by_pid,
                            reading.process_cpu,
                        )
                    })
                    .collect();
                let top_processes =
                    build_top_host_processes(&rows, reading.process_cpu, MAX_TOP_PROCESSES);
                (sessions, top_processes)
            }
            None => (
                probes
                    .iter()
                    .map(|probe| SessionResourceUsage {
                        session_id: probe.session_id.clone(),
                        pid: probe.pid,
                        worktree_path: probe.worktree_path.clone(),
                        cpu_percent: None,
                        resident_bytes: None,
                        process_count: None,
                        process_name: None,
                        processes: Vec::new(),
                    })
                    .collect(),
                Vec::new(),
            ),
        };

        HostResourceSnapshot {
            sampled_at_ms: wall_time_ms(),
            platform: std::env::consts::OS.to_string(),
            cpu_count: std::thread::available_parallelism()
                .map(|value| value.get() as u32)
                .unwrap_or(1),
            cpu_utilization: utilization,
            cpu_idle_ratio: utilization.map(cpu_idle_ratio),
            load_average_1m: reading.load_average_1m,
            memory_pressure: reading.memory_pressure,
            memory_total_bytes: memory.total_bytes,
            memory_used_bytes: memory.used_bytes,
            swap_total_bytes: memory.swap_total_bytes,
            swap_used_bytes: memory.swap_used_bytes,
            uptime_seconds: reading.uptime_seconds,
            disk_total_bytes,
            disk_free_bytes,
            process_count,
            sessions,
            top_processes,
            host_addresses: Vec::new(),
            host_name: None,
            unavailable,
        }
    }
}

/// What a supervisor lane launch checks before it opens a pane: free space on one volume and
/// the host's memory. `None` is a reading this host could not take; nothing is guessed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AdmissionReading {
    pub disk_free_bytes: Option<u64>,
    pub memory_total_bytes: Option<u64>,
    pub memory_available_bytes: Option<u64>,
}

/// [`AdmissionReading`] for `disk_path`'s volume. Reads only memory and disk, never the CPU
/// interval or the process table a full [`ResourceSampler::sample`] takes. Blocking: call it
/// from a blocking task.
pub fn admission_reading(disk_path: &Path) -> AdmissionReading {
    let (memory, (_, disk_free_bytes)) = platform::admission(disk_path);
    admission_from(memory, disk_free_bytes)
}

/// This machine's physical memory, read once per process (`hw.memsize`, `/proc/meminfo`
/// `MemTotal`, `GlobalMemoryStatusEx`); `None` where it cannot be read. A kernel query or a
/// procfs read, never disk I/O, so it is safe on any thread.
pub fn physical_memory_bytes() -> Option<u64> {
    static TOTAL: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *TOTAL.get_or_init(platform::physical_memory)
}

fn admission_from(memory: MemoryReading, disk_free_bytes: Option<u64>) -> AdmissionReading {
    let memory_available_bytes = match (memory.total_bytes, memory.used_bytes) {
        (Some(total), Some(used)) if used <= total => Some(total - used),
        _ => None,
    };
    AdmissionReading {
        disk_free_bytes,
        memory_total_bytes: memory
            .total_bytes
            .filter(|_| memory_available_bytes.is_some()),
        memory_available_bytes,
    }
}

fn wall_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// The idle complement of a utilization, clamped into `0.0..=1.0`.
pub fn cpu_idle_ratio(utilization: f32) -> f64 {
    (1.0 - f64::from(utilization)).clamp(0.0, 1.0)
}

/// Linux PSI (`/proc/pressure/memory`): the `some avg10` share of the last ten seconds in which
/// at least one task stalled on memory. `< 10` is nominal, `10..40` warning, `>= 40` critical.
/// A kernel built without PSI has no file (or refuses the read), and a line without a readable
/// `avg10` is `None`.
pub fn parse_linux_psi_memory(text: &str) -> Option<MemoryPressureLevel> {
    let line = text
        .lines()
        .find(|line| line.split_whitespace().next() == Some("some"))?;
    let avg10 = line
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse::<f64>()
        .ok()?;
    if !avg10.is_finite() || avg10 < 0.0 {
        return None;
    }
    Some(if avg10 < 10.0 {
        MemoryPressureLevel::Nominal
    } else if avg10 < 40.0 {
        MemoryPressureLevel::Warning
    } else {
        MemoryPressureLevel::Critical
    })
}

/// macOS `kern.memorystatus_vm_pressure_level`: `1` normal, `2` warn, `4` critical
/// (`NOTE_MEMORYSTATUS_PRESSURE_*`). Any other value is not a level this reader knows.
pub fn macos_pressure_level(level: u32) -> Option<MemoryPressureLevel> {
    match level {
        1 => Some(MemoryPressureLevel::Nominal),
        2 => Some(MemoryPressureLevel::Warning),
        4 => Some(MemoryPressureLevel::Critical),
        _ => None,
    }
}

/// Windows `MEMORYSTATUSEX::dwMemoryLoad`, the percent of physical memory in use:
/// `< 75` nominal, `75..90` warning, `>= 90` critical. Above 100 is not a percent.
pub fn windows_pressure_level(memory_load: u32) -> Option<MemoryPressureLevel> {
    match memory_load {
        0..75 => Some(MemoryPressureLevel::Nominal),
        75..90 => Some(MemoryPressureLevel::Warning),
        90..=100 => Some(MemoryPressureLevel::Critical),
        _ => None,
    }
}

pub fn utilization_from_counters(
    previous: CpuCounters,
    current: CpuCounters,
    elapsed: Duration,
) -> Option<f32> {
    if elapsed.is_zero() {
        return None;
    }
    // A counter that went backwards means the source was reset (or a 32-bit field wrapped);
    // there is no delta to report.
    let total = current.total.checked_sub(previous.total)?;
    let idle = current.idle.checked_sub(previous.idle)?;
    if total == 0 || idle > total {
        return None;
    }
    let busy = (total - idle) as f64 / total as f64;
    Some(busy.clamp(0.0, 1.0) as f32)
}

/// Returns the protection reason if `pid` must never be terminated from the Resource Viewer.
pub fn is_protected_pid_for_platform(
    pid: u32,
    daemon_pid: u32,
    extra_protected_pids: &[u32],
    is_windows: bool,
) -> Option<&'static str> {
    if pid == 0 {
        return Some("kernel");
    }
    if is_windows {
        if pid <= 4 {
            return Some("system");
        }
    } else if pid <= 1 {
        return Some("init");
    }
    if pid == daemon_pid {
        return Some("ferryx-daemon");
    }
    if extra_protected_pids.contains(&pid) {
        return Some("ferryx-client");
    }
    None
}

pub fn is_protected_pid(pid: u32, daemon_pid: u32, extra_protected_pids: &[u32]) -> bool {
    is_protected_pid_for_platform(pid, daemon_pid, extra_protected_pids, cfg!(windows)).is_some()
}

/// Immediately force-terminates `pid` (`SIGKILL` on Unix, `TerminateProcess` on Windows) after
/// verifying protection rules and optional `expected_started_at` process identity.
/// Blocking: must be called via `crate::ipc::run_blocking`.
pub fn kill_process(
    pid: u32,
    expected_started_at: Option<u64>,
    extra_protected_pids: &[u32],
) -> Result<(), KillProcessError> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(KillProcessError::InvalidPid { pid });
    }
    if let Some(reason) =
        is_protected_pid_for_platform(pid, std::process::id(), extra_protected_pids, cfg!(windows))
    {
        return Err(KillProcessError::Protected { pid, reason });
    }
    platform::kill_process(pid, expected_started_at)
}

fn attribute_sessions(probes: &[SessionProbe], rows: &[ProcessRow]) -> HashMap<u32, String> {
    let by_pid = pid_index(rows);
    let children = children_index(rows);
    let mut attributed = HashMap::new();
    for probe in probes {
        let Some(root) = probe.pid else {
            continue;
        };
        let Some(&root_index) = by_pid.get(&root) else {
            continue;
        };
        let mut stack = vec![root_index];
        while let Some(index) = stack.pop() {
            let pid = rows[index].pid;
            if attributed.contains_key(&pid) {
                continue;
            }
            attributed.insert(pid, probe.session_id.clone());
            if let Some(next) = children.get(&pid) {
                stack.extend(next.iter().copied());
            }
        }
    }
    attributed
}

/// Replaces each row's lifetime-average CPU with its rate since the previous sample when the
/// process was seen then. A pid whose start time changed or whose CPU time went backwards now
/// names a different process and keeps its lifetime average. A sample closer than [`MIN_CPU_DELTA`]
/// to the baseline repeats the previous rate and keeps the baseline, as the host utilization does.
fn apply_process_cpu_deltas(state: &mut SampleState, rows: &mut [ProcessRow], now: Instant) {
    let elapsed = state.processes_sampled_at.map(|at| now.duration_since(at));
    let fresh = elapsed.is_none_or(|elapsed| elapsed >= MIN_CPU_DELTA);
    let mut baseline = HashMap::with_capacity(rows.len());
    for row in rows.iter_mut() {
        let Some(cpu_time_ns) = row.cpu_time_ns else {
            continue;
        };
        if let (Some(&(previous_start, previous_ns, previous_percent)), Some(elapsed)) =
            (state.process_cpu_baseline.get(&row.pid), elapsed)
        {
            let same_identity = match (previous_start, row.started_at) {
                (Some(prev), Some(curr)) => prev == curr,
                (None, None) => true,
                _ => false,
            };
            if same_identity {
                match cpu_time_ns.checked_sub(previous_ns) {
                    Some(_) if !fresh => row.cpu_percent = previous_percent,
                    Some(delta) => {
                        row.cpu_percent = (delta as f64 / elapsed.as_nanos() as f64 * 100.0) as f32;
                    }
                    None => {}
                }
            }
        }
        baseline.insert(row.pid, (row.started_at, cpu_time_ns, row.cpu_percent));
    }
    if fresh {
        state.process_cpu_baseline = baseline;
        state.processes_sampled_at = Some(now);
    }
}

/// Strips control and bidirectional override characters and trims whitespace.
fn strip_control_and_bidi(raw: &str) -> String {
    raw.chars()
        .filter(|ch| {
            !ch.is_control()
                && !matches!(
                    *ch,
                    '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Sanitizes a host name without applying process-path or shell-wrapper stripping rules.
pub fn sanitize_host_name(raw: &str) -> String {
    strip_control_and_bidi(raw)
}

/// Sorts `processes` by resident memory descending, then CPU descending, then PID ascending,
/// and caps the slice at `max_rows` while reserving room for active CPU consumers (>= 0.5%) and
/// Ferryx session processes so runaway low-RSS workers are not hidden on >1,000-process hosts.
pub(crate) fn truncate_process_list(
    processes: &mut Vec<ProcessResourceInfo>,
    max_rows: usize,
) -> bool {
    let cmp_rows = |left: &ProcessResourceInfo, right: &ProcessResourceInfo| {
        right
            .resident_bytes
            .cmp(&left.resident_bytes)
            .then_with(|| {
                let r_cpu = right.cpu_percent.unwrap_or(-1.0);
                let l_cpu = left.cpu_percent.unwrap_or(-1.0);
                r_cpu.total_cmp(&l_cpu)
            })
            .then_with(|| left.pid.cmp(&right.pid))
    };
    processes.sort_by(cmp_rows);
    if processes.len() <= max_rows {
        return false;
    }
    let is_priority = |p: &ProcessResourceInfo| {
        p.session_id.is_some() || p.cpu_percent.is_some_and(|cpu| cpu >= 0.5)
    };
    let tail = processes.split_off(max_rows);
    let mut promoted: Vec<ProcessResourceInfo> =
        tail.into_iter().filter(|p| is_priority(p)).collect();
    if !promoted.is_empty() {
        promoted.sort_by(|left, right| {
            let r_cpu = right.cpu_percent.unwrap_or(-1.0);
            let l_cpu = left.cpu_percent.unwrap_or(-1.0);
            right
                .session_id
                .is_some()
                .cmp(&left.session_id.is_some())
                .then_with(|| r_cpu.total_cmp(&l_cpu))
                .then_with(|| left.pid.cmp(&right.pid))
        });
        let reserve = (max_rows / 4).max(1);
        promoted.truncate(reserve);
        // Replace the lowest-RSS non-priority entries at the end of `processes`.
        let mut replace_idx = processes.len();
        for candidate in promoted {
            while replace_idx > 0 && is_priority(&processes[replace_idx - 1]) {
                replace_idx -= 1;
            }
            if replace_idx == 0 {
                break;
            }
            replace_idx -= 1;
            processes[replace_idx] = candidate;
        }
        processes.sort_by(cmp_rows);
    }
    true
}

const MAX_PROCESS_NAME_CHARS: usize = 128;

/// Strips control/bidi characters and any leading filesystem path from a process name, keeping
/// non-path slashes such as Linux kernel thread names (`kworker/0:1`).
pub fn sanitize_process_name(raw: &str) -> String {
    let trimmed = strip_control_and_bidi(raw);
    if trimmed.is_empty() {
        return String::new();
    }
    // Login shells sometimes appear as `-/bin/zsh`.
    let candidate = trimmed
        .strip_prefix('-')
        .filter(|rest| looks_like_path(rest))
        .unwrap_or(&trimmed);
    let base = if looks_like_path(candidate) {
        candidate
            .rsplit(['/', '\\'])
            .find(|segment| !segment.is_empty())
            .unwrap_or(candidate)
    } else {
        candidate
    };
    let base = base.trim();
    let cleaned = if is_shell_wrapper(base) {
        base.trim_start_matches('-')
    } else {
        base
    };
    cleaned.chars().take(MAX_PROCESS_NAME_CHARS).collect()
}

fn looks_like_path(value: &str) -> bool {
    value.starts_with('/')
        || value.starts_with("~/")
        || value.starts_with('\\')
        || value.contains('\\')
        || (value.len() >= 3
            && value.as_bytes()[0].is_ascii_alphabetic()
            && value.as_bytes()[1] == b':'
            && matches!(value.as_bytes()[2], b'\\' | b'/'))
}

fn is_shell_wrapper(name: &str) -> bool {
    let base = name.trim().trim_start_matches('-').to_ascii_lowercase();
    matches!(
        base.as_str(),
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ash"
            | "csh"
            | "tcsh"
            | "ksh"
            | "nu"
            | "nushell"
            | "pwsh"
            | "pwsh.exe"
            | "powershell"
            | "powershell.exe"
            | "cmd"
            | "cmd.exe"
            | "login"
            | "su"
            | "sudo"
            | "env"
            | "script"
            | "conhost.exe"
            | "openconsole.exe"
    )
}

/// True for local container, VM, bridge, and host-internal interfaces whose RFC 1918 subnets
/// (`172.17.0.1`, `192.168.64.1`, `192.168.122.1`, etc.) repeat identically across unrelated
/// machines and must never be used to deduplicate SSH hosts. Tailscale interfaces are never
/// excluded here because tailnet IPs are accepted unconditionally before checking interface names.
fn is_virtual_or_bridge_interface(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    lower == "lo"
        || lower.starts_with("lo") && lower[2..].chars().all(|c| c.is_ascii_digit())
        || lower.starts_with("docker")
        || lower.starts_with("br-")
        || lower.starts_with("veth")
        || lower.starts_with("virbr")
        || lower.starts_with("podman")
        || lower.starts_with("cni")
        || lower.starts_with("flannel")
        || lower.starts_with("cali")
        || lower.starts_with("kube")
        || lower.starts_with("bridge")
        || lower.starts_with("vmnet")
        || lower.starts_with("vboxnet")
        || lower.starts_with("anpi")
        || lower.starts_with("awdl")
        || lower.starts_with("llw")
        || lower.starts_with("vethernet")
        || lower.contains("hyper-v")
        || lower.contains("wsl")
}

/// Filters `(interface_name, ip)` pairs down to private/Tailscale addresses for machine
/// deduplication: tailnet IPs are always kept first regardless of interface name, while RFC 1918
/// LAN IPs skip virtual/container/bridge interfaces so `docker0`/`virbr0`/`bridge100` cannot
/// collide across unrelated machines or evict real LAN IPs.
pub fn filter_interface_addresses(interfaces: &[(&str, std::net::IpAddr)]) -> Vec<String> {
    let mut tailnet: Vec<String> = interfaces
        .iter()
        .filter(|(_, ip)| crate::remote::endpoint_hints::is_tailnet_ip(*ip))
        .map(|(_, ip)| ip.to_string())
        .collect();
    tailnet.sort();
    tailnet.dedup();
    let mut lan: Vec<String> = interfaces
        .iter()
        .filter(|(name, ip)| {
            crate::remote::endpoint_hints::is_rfc1918_ip(*ip)
                && !is_virtual_or_bridge_interface(name)
        })
        .map(|(_, ip)| ip.to_string())
        .collect();
    lan.sort();
    lan.dedup();
    tailnet.extend(lan);
    tailnet.truncate(MAX_HOST_ADDRESSES);
    tailnet
}

/// Filters a list of interface IPs down to private/Tailscale addresses for machine deduplication
/// (tailnet first, then RFC 1918 LAN; never loopback, link-local, or public).
pub fn filter_host_addresses(ips: &[std::net::IpAddr]) -> Vec<String> {
    let pairs: Vec<(&str, std::net::IpAddr)> = ips.iter().copied().map(|ip| ("", ip)).collect();
    filter_interface_addresses(&pairs)
}

fn collect_host_addresses() -> Vec<String> {
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let pairs: Vec<(&str, std::net::IpAddr)> = interfaces
        .iter()
        .map(|iface| (iface.name.as_str(), iface.ip()))
        .collect();
    filter_interface_addresses(&pairs)
}

#[cfg(unix)]
fn local_host_name() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is a writable buffer of `buf.len()` bytes.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = sanitize_host_name(std::str::from_utf8(&buf[..len]).ok()?);
    (!name.is_empty() && !name.eq_ignore_ascii_case("localhost")).then_some(name)
}

#[cfg(windows)]
fn local_host_name() -> Option<String> {
    let raw = std::env::var("COMPUTERNAME").ok()?;
    let name = sanitize_host_name(&raw);
    (!name.is_empty() && !name.eq_ignore_ascii_case("localhost")).then_some(name)
}

#[cfg(not(any(unix, windows)))]
fn local_host_name() -> Option<String> {
    None
}

#[cfg(test)]
fn session_usage(
    probe: &SessionProbe,
    rows: &[ProcessRow],
    process_cpu: bool,
) -> SessionResourceUsage {
    let children = children_index(rows);
    let by_pid = pid_index(rows);
    session_usage_with_index(probe, rows, &children, &by_pid, process_cpu)
}

fn session_usage_with_index(
    probe: &SessionProbe,
    rows: &[ProcessRow],
    children: &HashMap<u32, Vec<usize>>,
    by_pid: &HashMap<u32, usize>,
    process_cpu: bool,
) -> SessionResourceUsage {
    let mut usage = SessionResourceUsage {
        session_id: probe.session_id.clone(),
        pid: probe.pid,
        worktree_path: probe.worktree_path.clone(),
        cpu_percent: None,
        resident_bytes: None,
        process_count: None,
        process_name: None,
        processes: Vec::new(),
    };
    let Some(root) = probe.pid else {
        return usage;
    };
    let Some(collected) = collect_tree(root, rows, children, by_pid) else {
        return usage;
    };
    usage.cpu_percent = process_cpu.then_some(collected.cpu);
    usage.resident_bytes = Some(collected.resident);
    usage.process_count = Some(collected.count);
    usage.process_name = pick_primary_process_name(&collected.nodes, process_cpu);
    usage.processes = build_process_list(
        &collected
            .nodes
            .iter()
            .map(|(row, _)| *row)
            .collect::<Vec<_>>(),
        process_cpu,
        MAX_SESSION_PROCESSES,
        false,
    );
    usage
}

fn children_index(rows: &[ProcessRow]) -> HashMap<u32, Vec<usize>> {
    let mut children: HashMap<u32, Vec<usize>> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        children.entry(row.parent).or_default().push(index);
    }
    children
}

fn pid_index(rows: &[ProcessRow]) -> HashMap<u32, usize> {
    rows.iter()
        .enumerate()
        .map(|(index, row)| (row.pid, index))
        .collect()
}

struct CollectedTree<'a> {
    cpu: f32,
    resident: u64,
    count: u32,
    nodes: Vec<(&'a ProcessRow, usize)>,
}

/// `None` when `root` is not in the table: its process already exited, which is a gap rather
/// than a tree of zero cost.
fn collect_tree<'a>(
    root: u32,
    rows: &'a [ProcessRow],
    children: &HashMap<u32, Vec<usize>>,
    by_pid: &HashMap<u32, usize>,
) -> Option<CollectedTree<'a>> {
    let root_index = *by_pid.get(&root)?;
    let mut cpu = 0.0f32;
    let mut resident = 0u64;
    let mut count = 0u32;
    let mut nodes = Vec::new();
    let mut queue = std::collections::VecDeque::from([(root_index, 0usize)]);
    let mut seen = vec![false; rows.len()];
    while let Some((index, depth)) = queue.pop_front() {
        if seen[index] {
            continue;
        }
        seen[index] = true;
        let row = &rows[index];
        cpu += row.cpu_percent;
        resident = resident.saturating_add(row.resident_bytes);
        count += 1;
        nodes.push((row, depth));
        if let Some(next) = children.get(&row.pid) {
            for &child in next {
                queue.push_back((child, depth + 1));
            }
        }
    }
    Some(CollectedTree {
        cpu,
        resident,
        count,
        nodes,
    })
}

fn finite_cpu(value: f32) -> f32 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

fn pick_primary_process_name(tree: &[(&ProcessRow, usize)], process_cpu: bool) -> Option<String> {
    let named: Vec<(&ProcessRow, usize)> = tree
        .iter()
        .copied()
        .filter(|(row, _)| !row.name.is_empty())
        .collect();
    if named.is_empty() {
        return None;
    }
    let non_shell: Vec<(&ProcessRow, usize)> = named
        .iter()
        .copied()
        .filter(|(row, _)| !is_shell_wrapper(&row.name))
        .collect();
    let pool = if non_shell.is_empty() {
        &named
    } else {
        &non_shell
    };
    let active_cpu = process_cpu
        && pool
            .iter()
            .any(|(row, _)| finite_cpu(row.cpu_percent) >= 1.0);
    let best = pool.iter().max_by(|(a, depth_a), (b, depth_b)| {
        let cpu_cmp = finite_cpu(a.cpu_percent).total_cmp(&finite_cpu(b.cpu_percent));
        if active_cpu {
            cpu_cmp
                .then_with(|| a.resident_bytes.cmp(&b.resident_bytes))
                .then_with(|| depth_a.cmp(depth_b))
                .then_with(|| a.pid.cmp(&b.pid))
        } else {
            a.resident_bytes
                .cmp(&b.resident_bytes)
                .then(cpu_cmp)
                .then_with(|| depth_a.cmp(depth_b))
                .then_with(|| a.pid.cmp(&b.pid))
        }
    })?;
    let name = best.0.name.as_str();
    Some(if is_shell_wrapper(name) {
        name.trim_start_matches('-').to_owned()
    } else {
        name.to_owned()
    })
}

fn build_top_host_processes(
    rows: &[ProcessRow],
    process_cpu: bool,
    limit: usize,
) -> Vec<ProcessResourceUsage> {
    let refs: Vec<&ProcessRow> = rows.iter().collect();
    build_process_list(&refs, process_cpu, limit, true)
}

fn build_process_list(
    rows: &[&ProcessRow],
    process_cpu: bool,
    limit: usize,
    require_nonzero_cost: bool,
) -> Vec<ProcessResourceUsage> {
    let mut candidates: Vec<&ProcessRow> = rows
        .iter()
        .copied()
        .filter(|row| {
            !row.name.is_empty()
                && (!require_nonzero_cost
                    || row.resident_bytes > 0
                    || (process_cpu && finite_cpu(row.cpu_percent) > 0.0))
        })
        .collect();
    if candidates.is_empty() || limit == 0 {
        return Vec::new();
    }

    let mut chosen_pids = std::collections::HashSet::with_capacity(limit);
    let mut chosen: Vec<&ProcessRow> = Vec::with_capacity(limit.min(candidates.len()));

    // Reserve up to half the slots for actively CPU-heavy processes so a busy low-RSS worker
    // (e.g. a compiler or tight loop) is not hidden behind larger idle processes.
    if process_cpu && candidates.len() > limit {
        let mut by_cpu = candidates.clone();
        by_cpu.sort_by(|a, b| {
            finite_cpu(b.cpu_percent)
                .total_cmp(&finite_cpu(a.cpu_percent))
                .then_with(|| b.resident_bytes.cmp(&a.resident_bytes))
                .then_with(|| a.pid.cmp(&b.pid))
        });
        for row in by_cpu
            .into_iter()
            .filter(|row| finite_cpu(row.cpu_percent) >= 0.5)
            .take(limit / 2)
        {
            if chosen_pids.insert(row.pid) {
                chosen.push(row);
            }
        }
    }

    candidates.sort_by(|a, b| {
        b.resident_bytes
            .cmp(&a.resident_bytes)
            .then_with(|| finite_cpu(b.cpu_percent).total_cmp(&finite_cpu(a.cpu_percent)))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    for row in candidates {
        if chosen.len() >= limit {
            break;
        }
        if chosen_pids.insert(row.pid) {
            chosen.push(row);
        }
    }

    chosen.sort_by(|a, b| {
        b.resident_bytes
            .cmp(&a.resident_bytes)
            .then_with(|| finite_cpu(b.cpu_percent).total_cmp(&finite_cpu(a.cpu_percent)))
            .then_with(|| a.pid.cmp(&b.pid))
    });

    chosen
        .into_iter()
        .map(|row| ProcessResourceUsage {
            pid: row.pid,
            name: if is_shell_wrapper(&row.name) {
                row.name.trim_start_matches('-').to_owned()
            } else {
                row.name.clone()
            },
            cpu_percent: process_cpu.then_some(finite_cpu(row.cpu_percent)),
            resident_bytes: (row.resident_bytes > 0).then_some(row.resident_bytes),
        })
        .collect()
}

/// Columns are user, nice, system, idle, iowait, irq, softirq, steal. Idle time is
/// `idle + iowait`: iowait is time no CPU spent running anything, which is the kernel's own
/// definition and counting it as busy would report an idle machine as loaded.
pub fn parse_proc_stat(text: &str) -> Option<CpuCounters> {
    let line = text.lines().find(|line| line.starts_with("cpu "))?;
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|value| value.parse::<u64>().ok())
        .collect();
    if values.len() < 4 {
        return None;
    }
    let total: u64 = values.iter().sum();
    let idle = values[3] + values.get(4).copied().unwrap_or(0);
    Some(CpuCounters { total, idle })
}

/// `MemAvailable` is the kernel's own estimate of what a new workload could claim. Kernels
/// older than 3.14 do not print it, and free + buffers + cached + reclaimable is the documented
/// fallback for them.
pub fn parse_meminfo(text: &str) -> MemoryReading {
    let mut reading = MemoryReading::default();
    let mut free = None;
    let mut buffers = 0u64;
    let mut cached = 0u64;
    let mut reclaimable = 0u64;
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let value = rest
            .split_whitespace()
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .map(|value| value.saturating_mul(1024));
        match key.trim() {
            "MemTotal" => reading.total_bytes = value,
            "MemFree" => free = value,
            "Buffers" => buffers = value.unwrap_or(0),
            "Cached" => cached = value.unwrap_or(0),
            "SReclaimable" => reclaimable = value.unwrap_or(0),
            "SwapTotal" => reading.swap_total_bytes = value,
            "SwapFree" => {
                reading.swap_used_bytes = match (reading.swap_total_bytes, value) {
                    (Some(total), Some(free_swap)) => Some(total.saturating_sub(free_swap)),
                    _ => None,
                }
            }
            _ => {}
        }
    }
    let available = parse_meminfo_available(text);
    if let (Some(total), Some(available)) = (
        reading.total_bytes,
        available.or_else(|| {
            free.map(|free| {
                free.saturating_add(buffers)
                    .saturating_add(cached)
                    .saturating_add(reclaimable)
            })
        }),
    ) {
        reading.used_bytes = Some(total.saturating_sub(available));
    }
    if let (Some(total), Some(used)) = (reading.swap_total_bytes, reading.swap_used_bytes) {
        if used > total {
            reading.swap_used_bytes = Some(total);
        }
    }
    reading
}

fn parse_meminfo_available(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse::<u64>().ok())
        .map(|value| value.saturating_mul(1024))
}

/// One `/proc/<pid>/stat` line, reduced to the fields the process table needs. Times are in
/// clock ticks and the resident size in pages, as the kernel prints them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcPidStat {
    pub pid: u32,
    pub parent: u32,
    pub name: String,
    pub cpu_ticks: u64,
    pub start_ticks: u64,
    pub rss_pages: u64,
}

impl ProcPidStat {
    /// `uptime_ticks` is the host uptime in the same clock ticks as `start_ticks`.
    pub fn to_row(self, ticks_per_second: u64, page_size: u64, uptime_ticks: u64) -> ProcessRow {
        let cpu_time_ns = (u128::from(self.cpu_ticks) * 1_000_000_000
            / u128::from(ticks_per_second.max(1))) as u64;
        ProcessRow {
            pid: self.pid,
            parent: self.parent,
            name: self.name,
            started_at: Some(self.start_ticks),
            resident_bytes: self.rss_pages.saturating_mul(page_size),
            cpu_percent: lifetime_cpu_percent(
                self.cpu_ticks,
                uptime_ticks.saturating_sub(self.start_ticks),
            ),
            cpu_time_ns: Some(cpu_time_ns),
            metrics_readable: true,
        }
    }
}

/// The command name (field 2) is parenthesized and may itself contain spaces and parentheses, so
/// the remaining fields are counted from the last `)`. A line missing any needed field is
/// rejected rather than read with a default.
pub fn parse_proc_pid_stat(text: &str) -> Option<ProcPidStat> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    if open >= close {
        return None;
    }
    let pid = text.get(..open)?.trim().parse::<u32>().ok()?;
    let name = sanitize_process_name(text.get(open + 1..close)?);
    let fields: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    // `fields[0]` is field 3 (state) in proc(5) numbering.
    let field = |number: usize| -> Option<u64> { fields.get(number - 3)?.parse::<u64>().ok() };
    Some(ProcPidStat {
        pid,
        parent: u32::try_from(field(4)?).ok()?,
        name,
        cpu_ticks: field(14)?.checked_add(field(15)?)?,
        start_ticks: field(22)?,
        rss_pages: field(24)?,
    })
}

/// Average CPU over the process lifetime, as a share of one core: what `ps` prints as `%cpu` on
/// Linux, and the best figure for a process seen for the first time.
pub fn lifetime_cpu_percent(cpu_time: u64, age: u64) -> f32 {
    if age == 0 {
        return 0.0;
    }
    (cpu_time as f64 / age as f64 * 100.0) as f32
}

/// `host_cpu_load_info.cpu_ticks` is indexed user, system, idle, nice (`CPU_STATE_*`).
pub fn cpu_counters_from_ticks(ticks: &[u32]) -> Option<CpuCounters> {
    let idle = u64::from(*ticks.get(2)?);
    Some(CpuCounters {
        total: ticks.iter().map(|&value| u64::from(value)).sum(),
        idle,
    })
}

/// Free, inactive and speculative pages are all reclaimable and count as available; purgeable
/// pages overlap with those, so including them would count the same page twice.
pub fn vm_used_bytes(
    total_bytes: u64,
    page_size: u64,
    free: u32,
    inactive: u32,
    speculative: u32,
) -> u64 {
    let available_pages = u64::from(free) + u64::from(inactive) + u64::from(speculative);
    total_bytes.saturating_sub(available_pages.saturating_mul(page_size))
}

/// `GetSystemTimes` reports kernel time including idle time, so the total is kernel + user.
pub fn windows_cpu_counters(idle: u64, kernel: u64, user: u64) -> CpuCounters {
    CpuCounters {
        total: kernel.saturating_add(user),
        idle,
    }
}

/// `GlobalMemoryStatusEx` figures. Swap is the commit limit and its free part, the same
/// quantities `Win32_OperatingSystem` reports as total and free virtual memory.
pub fn windows_memory(
    total_phys: u64,
    avail_phys: u64,
    total_page_file: u64,
    avail_page_file: u64,
) -> MemoryReading {
    MemoryReading {
        total_bytes: Some(total_phys),
        used_bytes: Some(total_phys.saturating_sub(avail_phys)),
        swap_total_bytes: Some(total_page_file),
        swap_used_bytes: Some(total_page_file.saturating_sub(avail_page_file)),
    }
}

pub fn parse_linux_loadavg(text: &str) -> Option<f32> {
    text.split_whitespace().next()?.parse::<f32>().ok()
}

/// macOS prints this as `{ sec = 1759..., usec = 0 } Thu Jan  1 ...`.
pub fn parse_boottime_secs(text: &str) -> Option<u64> {
    text.split("sec = ")
        .nth(1)?
        .split(',')
        .next()?
        .trim()
        .parse::<u64>()
        .ok()
}

pub fn parse_proc_uptime(text: &str) -> Option<u64> {
    text.split_whitespace()
        .next()?
        .parse::<f64>()
        .ok()
        .map(|seconds| seconds as u64)
}

#[cfg(any(target_os = "macos", windows))]
fn uptime_from_boot() -> Option<u64> {
    let boot_ms = crate::host_boot::host_boot_time_ms()?;
    Some(wall_time_ms().saturating_sub(boot_ms) / 1000)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn unix_disk_usage(path: &Path) -> (Option<u64>, Option<u64>) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return (None, None);
    };
    // SAFETY: `c_path` is a valid NUL-terminated C string that outlives the call, and
    // `statvfs` only writes into the `statvfs` value we pass by mutable reference.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return (None, None);
    }
    let block = stat.f_frsize;
    #[cfg(target_os = "macos")]
    let (blocks, available) = (u64::from(stat.f_blocks), u64::from(stat.f_bavail));
    #[cfg(not(target_os = "macos"))]
    let (blocks, available) = (stat.f_blocks, stat.f_bavail);
    (
        Some(blocks.saturating_mul(block)),
        Some(available.saturating_mul(block)),
    )
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;

    pub(super) fn physical_memory() -> Option<u64> {
        std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|text| parse_meminfo(&text).total_bytes)
    }

    pub(super) fn admission(disk_path: &Path) -> (MemoryReading, (Option<u64>, Option<u64>)) {
        let memory = std::fs::read_to_string("/proc/meminfo")
            .map(|text| parse_meminfo(&text))
            .unwrap_or_default();
        (memory, unix_disk_usage(disk_path))
    }

    pub(super) fn read(disk_path: &Path, with_processes: bool) -> PlatformReading {
        let uptime_seconds = std::fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|text| parse_proc_uptime(&text));
        PlatformReading {
            counters: cpu_counters(),
            memory: std::fs::read_to_string("/proc/meminfo")
                .map(|text| parse_meminfo(&text))
                .unwrap_or_default(),
            // A kernel without PSI has no file, or refuses the read with EOPNOTSUPP.
            memory_pressure: std::fs::read_to_string("/proc/pressure/memory")
                .ok()
                .and_then(|text| parse_linux_psi_memory(&text)),
            load_average_1m: std::fs::read_to_string("/proc/loadavg")
                .ok()
                .and_then(|text| parse_linux_loadavg(&text)),
            uptime_seconds,
            disk: unix_disk_usage(disk_path),
            processes: if with_processes {
                process_table(uptime_seconds)
            } else {
                None
            },
            process_cpu: true,
        }
    }

    pub(super) fn read_processes() -> (Option<Vec<ProcessRow>>, bool) {
        let uptime_seconds = std::fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|text| parse_proc_uptime(&text));
        (process_table(uptime_seconds), true)
    }

    pub(super) fn kill_process(
        pid: u32,
        expected_started_at: Option<u64>,
    ) -> Result<(), KillProcessError> {
        let raw_pid = pid as libc::pid_t;
        if let Some(expected) = expected_started_at {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(text) => {
                    let stat = parse_proc_pid_stat(&text).ok_or_else(|| KillProcessError::Io {
                        pid,
                        message: "failed to parse process stat".to_string(),
                    })?;
                    if stat.start_ticks != expected {
                        return Err(KillProcessError::IdentityMismatch { pid });
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // SAFETY: signal 0 checks existence and signalling permission.
                    let alive = unsafe { libc::kill(raw_pid, 0) } == 0;
                    if !alive {
                        return match std::io::Error::last_os_error().raw_os_error() {
                            Some(libc::ESRCH) => Err(KillProcessError::NotFound { pid }),
                            Some(libc::EPERM) => Err(KillProcessError::PermissionDenied { pid }),
                            _ => Err(KillProcessError::NotFound { pid }),
                        };
                    }
                    // Fail closed if the process exists (e.g. recycled PID or hidepid /proc):
                    // re-read `/proc/{pid}/stat` once to verify identity and never fall through
                    // to SIGKILL unverified.
                    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                        Ok(text) => {
                            let stat =
                                parse_proc_pid_stat(&text).ok_or_else(|| KillProcessError::Io {
                                    pid,
                                    message: "failed to parse process stat".to_string(),
                                })?;
                            if stat.start_ticks != expected {
                                return Err(KillProcessError::IdentityMismatch { pid });
                            }
                        }
                        Err(_) => {
                            return Err(KillProcessError::IdentityMismatch { pid });
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(KillProcessError::PermissionDenied { pid });
                }
                Err(error) => {
                    return Err(KillProcessError::Io {
                        pid,
                        message: error.to_string(),
                    });
                }
            }
        }
        // SAFETY: `raw_pid` is strictly positive and <= i32::MAX (validated by caller).
        if unsafe { libc::kill(raw_pid, libc::SIGKILL) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        Err(match err.raw_os_error() {
            Some(libc::ESRCH) => KillProcessError::NotFound { pid },
            Some(libc::EPERM) => KillProcessError::PermissionDenied { pid },
            _ => KillProcessError::Io {
                pid,
                message: err.to_string(),
            },
        })
    }

    pub(super) fn cpu_counters() -> Option<CpuCounters> {
        std::fs::read_to_string("/proc/stat")
            .ok()
            .and_then(|text| parse_proc_stat(&text))
    }

    /// A process that exits between the listing and its `stat` read is skipped. An empty
    /// listing means `/proc` is unreadable (this daemon is always in it), which is a gap.
    fn process_table(uptime_seconds: Option<u64>) -> Option<Vec<ProcessRow>> {
        // SAFETY: `sysconf` only reads a configuration value.
        let (ticks, page_size) = unsafe {
            (
                libc::sysconf(libc::_SC_CLK_TCK),
                libc::sysconf(libc::_SC_PAGESIZE),
            )
        };
        let (ticks, page_size) = (u64::try_from(ticks).ok()?, u64::try_from(page_size).ok()?);
        let uptime_ticks = uptime_seconds?.saturating_mul(ticks);
        let pids = crate::terminal::session::all_process_ids();
        if pids.is_empty() {
            return None;
        }
        Some(
            pids.into_iter()
                .filter_map(|pid| std::fs::read_to_string(format!("/proc/{pid}/stat")).ok())
                .filter_map(|text| parse_proc_pid_stat(&text))
                .map(|stat| stat.to_row(ticks, page_size, uptime_ticks))
                .collect(),
        )
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::ffi::CStr;
    use std::mem::MaybeUninit;
    use std::sync::OnceLock;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MachTimebase {
        numer: u32,
        denom: u32,
    }

    // Declared here rather than taken from `libc`, which deprecates its Mach bindings in favour of
    // the `mach2` crate.
    extern "C" {
        fn mach_host_self() -> libc::mach_port_t;
        fn mach_timebase_info(info: *mut MachTimebase) -> libc::kern_return_t;
    }

    /// One send right for the life of the process: `mach_host_self` adds a reference per call.
    fn host_port() -> libc::mach_port_t {
        static PORT: OnceLock<libc::mach_port_t> = OnceLock::new();
        // SAFETY: `mach_host_self` takes no arguments and cannot fail.
        *PORT.get_or_init(|| unsafe { mach_host_self() })
    }

    /// `proc_taskinfo` CPU times are Mach absolute time units, which are nanoseconds only on
    /// Intel; Apple silicon needs this ratio.
    fn timebase() -> MachTimebase {
        static TIMEBASE: OnceLock<MachTimebase> = OnceLock::new();
        *TIMEBASE.get_or_init(|| {
            let mut info = MachTimebase { numer: 1, denom: 1 };
            // SAFETY: `info` is a valid out-pointer for the duration of the call.
            if unsafe { mach_timebase_info(&mut info) } != libc::KERN_SUCCESS || info.denom == 0 {
                info = MachTimebase { numer: 1, denom: 1 };
            }
            info
        })
    }

    pub(super) fn physical_memory() -> Option<u64> {
        sysctl_value::<u64>(c"hw.memsize")
    }

    pub(super) fn admission(disk_path: &Path) -> (MemoryReading, (Option<u64>, Option<u64>)) {
        (memory(), unix_disk_usage(disk_path))
    }

    pub(super) fn read(disk_path: &Path, with_processes: bool) -> PlatformReading {
        PlatformReading {
            counters: cpu_counters(),
            memory: memory(),
            memory_pressure: sysctl_value::<u32>(c"kern.memorystatus_vm_pressure_level")
                .and_then(macos_pressure_level),
            load_average_1m: load_average_1m(),
            uptime_seconds: uptime_from_boot(),
            disk: unix_disk_usage(disk_path),
            processes: if with_processes {
                process_table()
            } else {
                None
            },
            process_cpu: true,
        }
    }

    pub(super) fn read_processes() -> (Option<Vec<ProcessRow>>, bool) {
        (process_table(), true)
    }

    pub(super) fn kill_process(
        pid: u32,
        expected_started_at: Option<u64>,
    ) -> Result<(), KillProcessError> {
        let raw_pid = pid as libc::pid_t;
        if let Some(expected) = expected_started_at {
            match macos_process_start_usec(pid) {
                Ok(actual) => {
                    if actual != expected {
                        return Err(KillProcessError::IdentityMismatch { pid });
                    }
                }
                Err(err) => return Err(err),
            }
        }
        // SAFETY: `raw_pid` is strictly positive and <= i32::MAX (validated by caller).
        if unsafe { libc::kill(raw_pid, libc::SIGKILL) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        Err(match err.raw_os_error() {
            Some(libc::ESRCH) => KillProcessError::NotFound { pid },
            Some(libc::EPERM) => KillProcessError::PermissionDenied { pid },
            _ => KillProcessError::Io {
                pid,
                message: err.to_string(),
            },
        })
    }

    fn macos_process_start_usec(pid: u32) -> Result<u64, KillProcessError> {
        // SAFETY: plain data; all-zero is a valid out-buffer.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as libc::c_int;
        // SAFETY: `info` is writable for `size` bytes.
        let read = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        if read == size {
            return Ok(info
                .pbi_start_tvsec
                .saturating_mul(1_000_000)
                .saturating_add(info.pbi_start_tvusec));
        }
        let errno = std::io::Error::last_os_error().raw_os_error();
        if errno == Some(libc::ESRCH) {
            return Err(KillProcessError::NotFound { pid });
        }
        let mut mib = [
            libc::CTL_KERN,
            libc::KERN_PROC,
            libc::KERN_PROC_PID,
            pid as libc::c_int,
        ];
        let mut entry = [0u8; KINFO_PROC_SIZE];
        let mut len = KINFO_PROC_SIZE;
        // SAFETY: `entry` is writable for `KINFO_PROC_SIZE` bytes.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                entry.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 && len == KINFO_PROC_SIZE {
            return Ok(entry_start_usec(&entry));
        }
        if rc == 0 && len == 0 {
            return Err(KillProcessError::NotFound { pid });
        }
        Err(if errno == Some(libc::EPERM) {
            KillProcessError::PermissionDenied { pid }
        } else {
            KillProcessError::NotFound { pid }
        })
    }

    pub(super) fn cpu_counters() -> Option<CpuCounters> {
        // SAFETY: plain data; all-zero is a valid value.
        let mut info: libc::host_cpu_load_info = unsafe { std::mem::zeroed() };
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
        // SAFETY: `info` holds `count` integers, which is the size passed in `count`.
        let result = unsafe {
            libc::host_statistics(
                host_port(),
                libc::HOST_CPU_LOAD_INFO,
                (&mut info as *mut libc::host_cpu_load_info).cast(),
                &mut count,
            )
        };
        if result != libc::KERN_SUCCESS {
            return None;
        }
        cpu_counters_from_ticks(&info.cpu_ticks)
    }

    /// A fixed-size `sysctl` value; `None` unless the kernel wrote exactly `size_of::<T>()` bytes.
    fn sysctl_value<T: Copy>(name: &CStr) -> Option<T> {
        let mut value = MaybeUninit::<T>::uninit();
        let mut size = std::mem::size_of::<T>();
        // SAFETY: `value` is writable for `size` bytes and no new value is set.
        let result = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        // SAFETY: the kernel filled all `size_of::<T>()` bytes.
        (result == 0 && size == std::mem::size_of::<T>()).then(|| unsafe { value.assume_init() })
    }

    fn memory() -> MemoryReading {
        let mut reading = MemoryReading::default();
        if let Some(total) = sysctl_value::<u64>(c"hw.memsize") {
            reading.total_bytes = Some(total);
            // SAFETY: plain data; all-zero is a valid value.
            let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
            let mut count = libc::HOST_VM_INFO64_COUNT;
            // SAFETY: `stats` holds `count` integers, which is the size passed in `count`.
            let result = unsafe {
                libc::host_statistics64(
                    host_port(),
                    libc::HOST_VM_INFO64,
                    (&mut stats as *mut libc::vm_statistics64).cast(),
                    &mut count,
                )
            };
            // SAFETY: `sysconf` only reads a configuration value.
            let page_size = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok();
            if let (libc::KERN_SUCCESS, Some(page_size)) = (result, page_size) {
                reading.used_bytes = Some(vm_used_bytes(
                    total,
                    page_size,
                    stats.free_count,
                    stats.inactive_count,
                    stats.speculative_count,
                ));
            }
        }
        if let Some(swap) = sysctl_value::<libc::xsw_usage>(c"vm.swapusage") {
            reading.swap_total_bytes = Some(swap.xsu_total);
            reading.swap_used_bytes = Some(swap.xsu_used.min(swap.xsu_total));
        }
        reading
    }

    fn load_average_1m() -> Option<f32> {
        let mut load = [0f64; 1];
        // SAFETY: `load` has room for the one sample requested.
        (unsafe { libc::getloadavg(load.as_mut_ptr(), 1) } == 1).then_some(load[0] as f32)
    }

    /// `libc` binds no `kinfo_proc` for Apple targets, so its fields are read by offset, as
    /// `terminal::foreground::macos` does (the layout is the same on arm64 and x86_64): the
    /// 296-byte `extern_proc` holds `p_starttime` at 0, `p_pid` at 40, and `p_comm` (`MAXCOMLEN + 1`
    /// bytes) at 243, and `eproc.e_ppid` follows at 560.
    const KINFO_PROC_SIZE: usize = 648;
    const P_STARTTIME_SEC: usize = 0;
    const P_STARTTIME_USEC: usize = 8;
    const P_PID: usize = 40;
    const P_COMM: usize = 243;
    const P_COMM_LEN: usize = 17;
    const E_PPID: usize = 560;

    /// The listing is the `kern.proc.all` sysctl that `ps` reads, because `proc_pidinfo` refuses
    /// other users' processes and would drop them, with their parent links, from the table.
    fn process_table() -> Option<Vec<ProcessRow>> {
        let table = kinfo_proc_table()?;
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or(0);
        let timebase = timebase();
        let (entries, _) = table.as_chunks::<KINFO_PROC_SIZE>();
        Some(
            entries
                .iter()
                .map(|entry| process_row(entry, now_ns, timebase))
                .collect(),
        )
    }

    fn kinfo_proc_table() -> Option<Vec<u8>> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL];
        // A table that grew past the buffer between the size query and the read answers ENOMEM.
        for _ in 0..3 {
            let mut len = 0usize;
            // SAFETY: a size query: no buffer is passed and nothing is set.
            let sized = unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    mib.len() as u32,
                    std::ptr::null_mut(),
                    &mut len,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if sized != 0 {
                return None;
            }
            len += 64 * KINFO_PROC_SIZE;
            let mut table = vec![0u8; len];
            // SAFETY: `table` is writable for `len` bytes, and the kernel stores in `len` how many
            // it wrote.
            let read = unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    mib.len() as u32,
                    table.as_mut_ptr().cast(),
                    &mut len,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if read == 0 {
                table.truncate(len - len % KINFO_PROC_SIZE);
                return (!table.is_empty()).then_some(table);
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOMEM) {
                return None;
            }
        }
        None
    }

    fn read_i32(entry: &[u8; KINFO_PROC_SIZE], offset: usize) -> i32 {
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(&entry[offset..offset + 4]);
        i32::from_ne_bytes(bytes)
    }

    fn entry_start_usec(entry: &[u8; KINFO_PROC_SIZE]) -> u64 {
        let mut start_sec = [0u8; 8];
        start_sec.copy_from_slice(&entry[P_STARTTIME_SEC..P_STARTTIME_SEC + 8]);
        u64::try_from(i64::from_ne_bytes(start_sec))
            .unwrap_or(0)
            .saturating_mul(1_000_000)
            .saturating_add(u64::try_from(read_i32(entry, P_STARTTIME_USEC)).unwrap_or(0))
    }

    fn entry_name(entry: &[u8; KINFO_PROC_SIZE], pid: i32) -> String {
        let mut buf = [0u8; 64];
        // SAFETY: `buf` is a writable buffer of `buf.len()` bytes.
        let written = unsafe {
            libc::proc_name(
                pid,
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len() as u32,
            )
        };
        if written > 0 {
            let slice = &buf[..(written as usize).min(buf.len())];
            let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
            let name = sanitize_process_name(&String::from_utf8_lossy(&slice[..end]));
            if !name.is_empty() {
                return name;
            }
        }
        let comm = &entry[P_COMM..P_COMM + P_COMM_LEN];
        let comm = &comm[..comm.iter().position(|&b| b == 0).unwrap_or(comm.len())];
        sanitize_process_name(&String::from_utf8_lossy(comm))
    }

    /// Another user's process does not expose its task info to this daemon; it is listed with its
    /// parent link, name and start time, but `metrics_readable = false` so memory and CPU are `None`.
    fn process_row(
        entry: &[u8; KINFO_PROC_SIZE],
        now_ns: u64,
        timebase: MachTimebase,
    ) -> ProcessRow {
        let pid = read_i32(entry, P_PID);
        let start_usec = entry_start_usec(entry);
        let mut row = ProcessRow {
            pid: pid as u32,
            parent: read_i32(entry, E_PPID) as u32,
            name: entry_name(entry, pid),
            started_at: Some(start_usec),
            resident_bytes: 0,
            cpu_percent: 0.0,
            cpu_time_ns: None,
            metrics_readable: false,
        };
        // SAFETY: plain data; all-zero is a valid value.
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        // SAFETY: `info` is writable for `size` bytes.
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTASKINFO,
                0,
                (&mut info as *mut libc::proc_taskinfo).cast(),
                size,
            )
        };
        if read != size {
            return row;
        }
        let ticks = info.pti_total_user.saturating_add(info.pti_total_system);
        let cpu_time_ns =
            (u128::from(ticks) * u128::from(timebase.numer) / u128::from(timebase.denom)) as u64;
        let start_ns = start_usec.saturating_mul(1_000);
        row.resident_bytes = info.pti_resident_size;
        row.cpu_percent = lifetime_cpu_percent(cpu_time_ns, now_ns.saturating_sub(start_ns));
        row.cpu_time_ns = Some(cpu_time_ns);
        row.metrics_readable = true;
        row
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, GetSystemTimes, OpenProcess, TerminateProcess,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    };

    pub(super) fn read_processes() -> (Option<Vec<ProcessRow>>, bool) {
        (process_table(), false)
    }

    pub(super) fn kill_process(
        pid: u32,
        expected_started_at: Option<u64>,
    ) -> Result<(), KillProcessError> {
        // SAFETY: plain values; returns null handle on failure.
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
                0,
                pid,
            )
        };
        if handle.is_null() {
            let code = unsafe { GetLastError() };
            return Err(match code {
                ERROR_ACCESS_DENIED => KillProcessError::PermissionDenied { pid },
                ERROR_INVALID_PARAMETER => KillProcessError::NotFound { pid },
                _ => KillProcessError::Io {
                    pid,
                    message: format!("OpenProcess failed with Win32 error {code}"),
                },
            });
        }
        // SAFETY: a fresh, valid process handle owned by nobody else.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        if let Some(expected) = expected_started_at {
            let zero = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            let (mut creation, mut exit, mut kernel, mut user) = (zero, zero, zero, zero);
            // SAFETY: valid process handle and four valid out-pointers.
            if unsafe {
                GetProcessTimes(
                    handle.as_raw_handle(),
                    &mut creation,
                    &mut exit,
                    &mut kernel,
                    &mut user,
                )
            } == 0
            {
                let code = unsafe { GetLastError() };
                return Err(KillProcessError::Io {
                    pid,
                    message: format!("GetProcessTimes failed with Win32 error {code}"),
                });
            }
            if filetime_to_unix_micros(filetime(creation)) != expected {
                return Err(KillProcessError::IdentityMismatch { pid });
            }
        }
        // SAFETY: valid process handle with PROCESS_TERMINATE right.
        if unsafe { TerminateProcess(handle.as_raw_handle(), 1) } != 0 {
            return Ok(());
        }
        let code = unsafe { GetLastError() };
        if code == ERROR_ACCESS_DENIED {
            // Check process exit timestamp rather than STILL_ACTIVE (259), which collides with a
            // real process exiting with code 259 or mid-teardown.
            let zero = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            let (mut creation, mut exit, mut kernel, mut user) = (zero, zero, zero, zero);
            // SAFETY: valid process handle and four valid out-pointers.
            if unsafe {
                GetProcessTimes(
                    handle.as_raw_handle(),
                    &mut creation,
                    &mut exit,
                    &mut kernel,
                    &mut user,
                )
            } != 0
                && filetime(exit) != 0
            {
                return Err(KillProcessError::NotFound { pid });
            }
            return Err(KillProcessError::PermissionDenied { pid });
        }
        Err(KillProcessError::Io {
            pid,
            message: format!("TerminateProcess failed with Win32 error {code}"),
        })
    }

    pub(super) fn physical_memory() -> Option<u64> {
        memory().0.total_bytes
    }

    pub(super) fn admission(disk_path: &Path) -> (MemoryReading, (Option<u64>, Option<u64>)) {
        (memory().0, disk_usage(disk_path))
    }

    pub(super) fn read(disk_path: &Path, with_processes: bool) -> PlatformReading {
        let (memory, memory_pressure) = memory();
        PlatformReading {
            counters: cpu_counters(),
            memory,
            memory_pressure,
            // Windows has no load average, and inventing one from the CPU queue would report a
            // different quantity under the same name.
            load_average_1m: None,
            uptime_seconds: uptime_from_boot(),
            disk: disk_usage(disk_path),
            processes: if with_processes {
                process_table()
            } else {
                None
            },
            // Per-process CPU would need a second reading per process; the tree reports `None`
            // rather than a fabricated share.
            process_cpu: false,
        }
    }

    fn filetime(value: FILETIME) -> u64 {
        (u64::from(value.dwHighDateTime) << 32) | u64::from(value.dwLowDateTime)
    }

    /// Converts a Windows 100-ns FILETIME (since 1601-01-01 UTC) to Unix epoch microseconds
    /// (~51 bits, fitting losslessly in JS IEEE-754 `Number.MAX_SAFE_INTEGER` until year 2255).
    fn filetime_to_unix_micros(ft: u64) -> u64 {
        const WINDOWS_TO_UNIX_EPOCH_100NS: u64 = 116_444_736_000_000_000;
        ft.saturating_sub(WINDOWS_TO_UNIX_EPOCH_100NS) / 10
    }

    pub(super) fn cpu_counters() -> Option<CpuCounters> {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut idle, mut kernel, mut user) = (zero, zero, zero);
        // SAFETY: three valid out-pointers for the duration of the call.
        if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
            return None;
        }
        Some(windows_cpu_counters(
            filetime(idle),
            filetime(kernel),
            filetime(user),
        ))
    }

    fn memory() -> (MemoryReading, Option<MemoryPressureLevel>) {
        // SAFETY: plain data; all-zero is a valid value.
        let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: `status` is a valid out-pointer whose `dwLength` is set.
        if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
            return (MemoryReading::default(), None);
        }
        (
            windows_memory(
                status.ullTotalPhys,
                status.ullAvailPhys,
                status.ullTotalPageFile,
                status.ullAvailPageFile,
            ),
            windows_pressure_level(status.dwMemoryLoad),
        )
    }

    fn disk_usage(path: &Path) -> (Option<u64>, Option<u64>) {
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
        // SAFETY: `wide` is NUL-terminated and outlives the call; the three out-pointers are valid.
        if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) } == 0
        {
            return (None, None);
        }
        (Some(total), Some(available))
    }

    /// A process this daemon cannot open (protected or another session's) is still counted, with
    /// no resident size.
    fn process_table() -> Option<Vec<ProcessRow>> {
        // SAFETY: plain values; returns INVALID_HANDLE_VALUE on failure.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return None;
        }
        // SAFETY: a fresh, valid snapshot handle owned by nobody else.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        // SAFETY: PROCESSENTRY32W is plain data; all-zero is valid.
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut rows = Vec::new();
        // SAFETY: valid snapshot handle and an entry whose dwSize is set.
        let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } != 0;
        while more {
            let exe_len = entry
                .szExeFile
                .iter()
                .position(|&ch| ch == 0)
                .unwrap_or(entry.szExeFile.len());
            let name =
                sanitize_process_name(&String::from_utf16_lossy(&entry.szExeFile[..exe_len]));
            let metrics = process_metrics(entry.th32ProcessID);
            let resident = metrics.and_then(|(ws, _)| ws);
            rows.push(ProcessRow {
                pid: entry.th32ProcessID,
                parent: entry.th32ParentProcessID,
                name,
                started_at: metrics.and_then(|(_, started_at)| started_at),
                resident_bytes: resident.unwrap_or(0),
                cpu_percent: 0.0,
                cpu_time_ns: None,
                metrics_readable: resident.is_some(),
            });
            // SAFETY: as above.
            more = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } != 0;
        }
        (!rows.is_empty()).then_some(rows)
    }

    fn process_metrics(pid: u32) -> Option<(Option<u64>, Option<u64>)> {
        // SAFETY: plain values; returns a null handle on failure.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        // SAFETY: a fresh, valid process handle owned by nobody else.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        // SAFETY: plain data; all-zero is valid.
        let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        // SAFETY: valid process handle and an out-pointer of `size` bytes.
        let ws = (unsafe { K32GetProcessMemoryInfo(handle.as_raw_handle(), &mut counters, size) }
            != 0)
            .then_some(counters.WorkingSetSize as u64);
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut creation, mut exit, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: valid process handle and four valid out-pointers.
        let started_at = (unsafe {
            GetProcessTimes(
                handle.as_raw_handle(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        } != 0)
            .then(|| filetime_to_unix_micros(filetime(creation)));
        Some((ws, started_at))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod platform {
    use super::*;

    pub(super) fn read_processes() -> (Option<Vec<ProcessRow>>, bool) {
        (None, false)
    }

    pub(super) fn kill_process(
        pid: u32,
        _expected_started_at: Option<u64>,
    ) -> Result<(), KillProcessError> {
        Err(KillProcessError::Io {
            pid,
            message: "process termination is unsupported on this platform".to_string(),
        })
    }

    pub(super) fn physical_memory() -> Option<u64> {
        None
    }

    pub(super) fn admission(_: &Path) -> (MemoryReading, (Option<u64>, Option<u64>)) {
        (MemoryReading::default(), (None, None))
    }

    pub(super) fn read(_: &Path, _: bool) -> PlatformReading {
        PlatformReading {
            counters: None,
            memory: MemoryReading::default(),
            memory_pressure: None,
            load_average_1m: None,
            uptime_seconds: None,
            disk: (None, None),
            processes: None,
            process_cpu: false,
        }
    }

    pub(super) fn cpu_counters() -> Option<CpuCounters> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probes() -> Vec<SessionProbe> {
        vec![
            SessionProbe {
                session_id: "s1".to_string(),
                pid: Some(100),
                worktree_path: Some("/tmp/wt".to_string()),
            },
            SessionProbe {
                session_id: "s2".to_string(),
                pid: None,
                worktree_path: None,
            },
        ]
    }

    #[test]
    fn admission_reading_reports_available_memory_only_when_it_adds_up() {
        let memory = |total, used| MemoryReading {
            total_bytes: total,
            used_bytes: used,
            ..MemoryReading::default()
        };
        assert_eq!(
            admission_from(memory(Some(100), Some(30)), Some(7)),
            AdmissionReading {
                disk_free_bytes: Some(7),
                memory_total_bytes: Some(100),
                memory_available_bytes: Some(70),
            }
        );
        for (total, used) in [(Some(100), None), (None, Some(30)), (Some(10), Some(30))] {
            assert_eq!(
                admission_from(memory(total, used), None),
                AdmissionReading::default(),
                "{total:?}/{used:?}"
            );
        }
    }

    // Whatever this host can read, a real reading never reports more free memory than it has.
    #[test]
    fn admission_reading_of_this_host_is_consistent() {
        let reading = admission_reading(&std::env::temp_dir());
        if let (Some(total), Some(available)) =
            (reading.memory_total_bytes, reading.memory_available_bytes)
        {
            assert!(available <= total);
        }
    }

    #[test]
    fn utilization_differences_counters_over_the_interval() {
        let previous = CpuCounters {
            total: 1_000,
            idle: 900,
        };
        let current = CpuCounters {
            total: 2_000,
            idle: 1_300,
        };
        let utilization =
            utilization_from_counters(previous, current, Duration::from_secs(1)).unwrap();
        assert!((utilization - 0.6).abs() < 0.0001, "got {utilization}");
    }

    #[test]
    fn utilization_refuses_a_reset_or_empty_interval() {
        let previous = CpuCounters {
            total: 1_000,
            idle: 900,
        };
        let reset = CpuCounters { total: 10, idle: 1 };
        assert_eq!(
            utilization_from_counters(previous, reset, Duration::from_secs(1)),
            None
        );
        assert_eq!(
            utilization_from_counters(previous, previous, Duration::from_secs(1)),
            None
        );
        assert_eq!(
            utilization_from_counters(previous, previous, Duration::ZERO),
            None
        );
    }

    #[test]
    fn proc_stat_sums_every_column_and_treats_iowait_as_idle() {
        let text = "cpu  100 0 50 800 50 0 0 0 0 0\ncpu0 1 2 3 4 5\n";
        let counters = parse_proc_stat(text).unwrap();
        assert_eq!(counters.total, 1_000);
        assert_eq!(counters.idle, 850);
    }

    #[test]
    fn meminfo_prefers_available_and_falls_back_to_reclaimable_pages() {
        let with_available = "\
MemTotal:       16000000 kB
MemFree:         1000000 kB
MemAvailable:    6000000 kB
Buffers:          200000 kB
Cached:          3000000 kB
SwapTotal:       2000000 kB
SwapFree:        1500000 kB
";
        let reading = parse_meminfo(with_available);
        assert_eq!(reading.total_bytes, Some(16_000_000 * 1024));
        assert_eq!(reading.used_bytes, Some(10_000_000 * 1024));
        assert_eq!(reading.swap_used_bytes, Some(500_000 * 1024));

        let without_available = "\
MemTotal:       16000000 kB
MemFree:         1000000 kB
Buffers:          200000 kB
Cached:          3000000 kB
SReclaimable:     100000 kB
";
        let reading = parse_meminfo(without_available);
        assert_eq!(reading.used_bytes, Some(11_700_000 * 1024));
        assert_eq!(reading.swap_total_bytes, None);
    }

    #[test]
    fn proc_files_missing_fields_report_gaps_instead_of_zeros() {
        let reading = parse_meminfo("MemFree: 1000 kB\nMemAvailable: 2000 kB\nSwapFree: 10 kB\n");
        assert_eq!(
            reading,
            MemoryReading::default(),
            "no MemTotal or SwapTotal: nothing to report"
        );
        let reading = parse_meminfo("MemTotal: 4000 kB\nSwapTotal: garbage kB\nSwapFree: 10 kB\n");
        assert_eq!(reading.total_bytes, Some(4_000 * 1024));
        assert_eq!(reading.used_bytes, None, "neither MemAvailable nor MemFree");
        assert_eq!(
            (reading.swap_total_bytes, reading.swap_used_bytes),
            (None, None)
        );
        assert_eq!(parse_proc_stat("intr 1 2 3\ncpu0 1 2 3 4\n"), None);
        assert_eq!(parse_proc_stat("cpu  1 2 3\n"), None);
        assert_eq!(parse_proc_uptime(""), None);
        assert_eq!(parse_linux_loadavg(""), None);
    }

    #[test]
    fn vm_statistics_count_free_inactive_and_speculative_as_available() {
        let total = 64 * 1024 * 1024 * 1024u64;
        let available = (10_000 + 20_000 + 5_000) * 16_384u64;
        assert_eq!(
            vm_used_bytes(total, 16_384, 10_000, 20_000, 5_000),
            total - available
        );
        assert_eq!(
            vm_used_bytes(1024, 16_384, 10, 0, 0),
            0,
            "available beyond total saturates"
        );
    }

    #[test]
    fn load_average_boottime_and_uptime_parsers() {
        assert_eq!(
            parse_linux_loadavg("0.42 0.30 0.20 1/400 12345"),
            Some(0.42)
        );
        assert_eq!(
            parse_boottime_secs("{ sec = 1759000000, usec = 0 } Thu Jan  1 00:00:00 2026"),
            Some(1_759_000_000)
        );
        assert_eq!(parse_proc_uptime("12345.67 98765.43\n"), Some(12_345));
    }

    /// `(pid, parent, resident KiB, cpu %)` per row.
    fn rows(table: &[(u32, u32, u64, f32)]) -> Vec<ProcessRow> {
        table
            .iter()
            .map(|&(pid, parent, kib, cpu_percent)| ProcessRow {
                pid,
                parent,
                name: format!("proc-{pid}"),
                started_at: Some(1_000 + u64::from(pid)),
                resident_bytes: kib * 1024,
                cpu_percent,
                cpu_time_ns: None,
                metrics_readable: true,
            })
            .collect()
    }

    fn named_rows(table: &[(u32, u32, &str, u64, f32)]) -> Vec<ProcessRow> {
        table
            .iter()
            .map(|&(pid, parent, name, kib, cpu_percent)| ProcessRow {
                pid,
                parent,
                name: sanitize_process_name(name),
                started_at: Some(1_000 + u64::from(pid)),
                resident_bytes: kib * 1024,
                cpu_percent,
                cpu_time_ns: None,
                metrics_readable: true,
            })
            .collect()
    }

    #[test]
    fn session_usage_prefers_active_non_shell_process_name_and_lists_tree() {
        let table = named_rows(&[
            (100, 1, "-zsh", 4_000, 0.0),
            (101, 100, "sh", 1_000, 0.0),
            (102, 101, "mhc", 180_000, 0.4),
            (103, 102, "rustc", 900_000, 85.0),
            (999, 1, "unrelated", 2_000_000, 5.0),
        ]);
        let usage = session_usage(&probes()[0], &table, true);
        assert_eq!(usage.process_name.as_deref(), Some("rustc"));
        assert_eq!(usage.processes.len(), 4);
        assert_eq!(usage.processes[0].name, "rustc");
        assert_eq!(usage.processes[1].name, "mhc");
        assert!(usage.processes.iter().any(|p| p.name == "zsh"));

        // Idle login shell falls back cleanly without its leading dash.
        let idle_shell = named_rows(&[(100, 1, "-zsh", 4_000, 0.0)]);
        let idle_usage = session_usage(&probes()[0], &idle_shell, true);
        assert_eq!(idle_usage.process_name.as_deref(), Some("zsh"));
        assert_eq!(idle_usage.processes.len(), 1);
        assert_eq!(idle_usage.processes[0].name, "zsh");
    }

    #[test]
    fn host_top_processes_include_busy_cpu_workers_and_top_memory_consumers() {
        let mut table = Vec::new();
        for i in 1..=15u32 {
            table.push(ProcessRow {
                pid: i,
                parent: 1,
                name: format!("mem-{i}"),
                started_at: Some(1_000 + u64::from(i)),
                resident_bytes: u64::from(i) * 10 * 1024 * 1024,
                cpu_percent: 0.0,
                cpu_time_ns: None,
                metrics_readable: true,
            });
        }
        table.push(ProcessRow {
            pid: 99,
            parent: 1,
            name: "busy-worker".into(),
            started_at: Some(1_099),
            resident_bytes: 1024 * 1024,
            cpu_percent: 78.5,
            cpu_time_ns: None,
            metrics_readable: true,
        });
        let top = build_top_host_processes(&table, true, MAX_TOP_PROCESSES);
        assert_eq!(top.len(), MAX_TOP_PROCESSES);
        assert!(top
            .iter()
            .any(|p| p.pid == 99 && p.name == "busy-worker" && p.cpu_percent == Some(78.5)));
        assert_eq!(top[0].name, "mem-15");
    }

    #[test]
    fn sanitize_process_name_strips_paths_and_controls_but_keeps_kernel_slashes() {
        assert_eq!(sanitize_process_name("/usr/local/bin/cargo"), "cargo");
        assert_eq!(
            sanitize_process_name("C:\\Windows\\System32\\cmd.exe"),
            "cmd.exe"
        );
        assert_eq!(sanitize_process_name("-/bin/zsh"), "zsh");
        assert_eq!(sanitize_process_name("-zsh"), "zsh");
        assert_eq!(sanitize_process_name("kworker/0:1"), "kworker/0:1");
        assert_eq!(
            sanitize_process_name("tmux: server (1)"),
            "tmux: server (1)"
        );
        assert_eq!(sanitize_process_name("bad\u{202e}\x1bname"), "badname");
    }

    #[test]
    fn filter_host_addresses_keeps_only_tailnet_then_lan_ips() {
        let ips: Vec<std::net::IpAddr> = vec![
            "127.0.0.1".parse().unwrap(),
            "169.254.1.2".parse().unwrap(),
            "8.8.8.8".parse().unwrap(),
            "192.168.1.40".parse().unwrap(),
            "100.90.254.115".parse().unwrap(),
            "100.90.254.115".parse().unwrap(),
            "10.0.0.5".parse().unwrap(),
        ];
        assert_eq!(
            filter_host_addresses(&ips),
            vec!["100.90.254.115", "10.0.0.5", "192.168.1.40"]
        );
    }

    #[test]
    fn filter_interface_addresses_drops_virtual_bridges_but_keeps_tailnet_on_utun() {
        let interfaces: Vec<(&str, std::net::IpAddr)> = vec![
            ("utun4", "100.90.254.115".parse().unwrap()),
            ("tailscale0", "fd7a:115c:a1e0::42".parse().unwrap()),
            ("docker0", "172.17.0.1".parse().unwrap()),
            ("br-abcdef0123", "172.18.0.1".parse().unwrap()),
            ("virbr0", "192.168.122.1".parse().unwrap()),
            ("bridge100", "192.168.64.1".parse().unwrap()),
            ("vmnet8", "172.16.42.1".parse().unwrap()),
            ("en0", "192.168.1.40".parse().unwrap()),
            ("eth0", "10.0.0.5".parse().unwrap()),
        ];
        assert_eq!(
            filter_interface_addresses(&interfaces),
            vec![
                "100.90.254.115",
                "fd7a:115c:a1e0::42",
                "10.0.0.5",
                "192.168.1.40"
            ]
        );
    }

    #[test]
    fn sanitize_host_name_preserves_non_path_names_and_strips_control_chars() {
        assert_eq!(sanitize_host_name("bad\u{202e}\x1b-host"), "bad-host");
        assert_eq!(sanitize_host_name("-bash"), "-bash");
    }

    #[test]
    fn build_process_list_handles_nan_cpu_without_panicking() {
        let table = vec![
            ProcessRow {
                pid: 1,
                parent: 0,
                name: "nan-proc".into(),
                started_at: Some(1),
                resident_bytes: 1024,
                cpu_percent: f32::NAN,
                cpu_time_ns: None,
                metrics_readable: true,
            },
            ProcessRow {
                pid: 2,
                parent: 0,
                name: "ok-proc".into(),
                started_at: Some(2),
                resident_bytes: 2048,
                cpu_percent: 5.0,
                cpu_time_ns: None,
                metrics_readable: true,
            },
        ];
        let top = build_top_host_processes(&table, true, MAX_TOP_PROCESSES);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].name, "ok-proc");
        assert_eq!(top[1].cpu_percent, Some(0.0));
    }

    #[test]
    fn session_usage_sums_the_whole_process_tree() {
        let table = rows(&[
            (100, 1, 1000, 0.5),
            (101, 100, 2000, 1.0),
            (102, 101, 500, 0.25),
            (999, 1, 8000, 9.0),
        ]);
        let usage = session_usage(&probes()[0], &table, true);
        assert_eq!(usage.process_count, Some(3));
        assert_eq!(usage.resident_bytes, Some((1000 + 2000 + 500) * 1024));
        assert!((usage.cpu_percent.unwrap() - 1.75).abs() < 0.0001);
    }

    #[test]
    fn a_host_without_per_process_cpu_reports_memory_and_count_but_no_share() {
        let table = rows(&[(100, 1, 1000, 0.5), (101, 100, 2000, 1.0)]);
        let usage = session_usage(&probes()[0], &table, false);
        assert_eq!(usage.cpu_percent, None);
        assert_eq!(usage.resident_bytes, Some(3000 * 1024));
        assert_eq!(usage.process_count, Some(2));
    }

    #[test]
    fn session_usage_without_a_live_process_reports_nothing_rather_than_zero() {
        let table = rows(&[(999, 1, 8000, 9.0)]);
        let usage = session_usage(&probes()[0], &table, true);
        assert_eq!(usage.pid, Some(100));
        assert_eq!(usage.cpu_percent, None);
        assert_eq!(usage.resident_bytes, None);
        assert_eq!(usage.process_count, None);
    }

    #[test]
    fn sampler_names_every_metric_it_could_not_read() {
        let sampler = ResourceSampler::new();
        let snapshot = sampler.sample_reading(
            &probes(),
            PlatformReading {
                counters: None,
                memory: MemoryReading::default(),
                memory_pressure: None,
                load_average_1m: None,
                uptime_seconds: None,
                disk: (None, None),
                processes: None,
                process_cpu: false,
            },
        );
        assert!(snapshot.unavailable.contains(&"cpuUtilization".to_string()));
        assert_eq!(
            snapshot.cpu_idle_ratio, None,
            "no utilization, no idle share"
        );
        assert_eq!(snapshot.sessions.len(), 2);
        assert_eq!(snapshot.sessions[1].session_id, "s2");
        assert_eq!(snapshot.sessions[1].pid, None);
        assert!(snapshot.cpu_count >= 1);
    }

    #[test]
    fn consecutive_samples_report_utilization_once_counters_exist() {
        let sampler = ResourceSampler::new();
        let reading = |total, idle| PlatformReading {
            counters: Some(CpuCounters { total, idle }),
            memory: MemoryReading::default(),
            memory_pressure: None,
            load_average_1m: None,
            uptime_seconds: None,
            disk: (None, None),
            processes: None,
            process_cpu: false,
        };
        let first = sampler.sample_reading(&probes(), reading(100, 50));
        assert!(first.cpu_utilization.is_none());
        sampler.state.lock().sampled_at = Some(Instant::now() - MIN_CPU_DELTA);
        let second = sampler.sample_reading(&probes(), reading(200, 75));
        match second.cpu_utilization {
            Some(value) => {
                assert!((0.0..=1.0).contains(&value));
                let idle = second
                    .cpu_idle_ratio
                    .expect("idle share beside utilization");
                assert!((idle - (1.0 - f64::from(value))).abs() < 1e-6);
            }
            None => assert!(second.unavailable.contains(&"cpuUtilization".to_string())),
        }
    }

    #[test]
    fn linux_psi_memory_maps_some_avg10_onto_the_three_levels() {
        let psi = |avg10: &str| {
            format!("some avg10={avg10} avg60=1.00 avg300=0.50 total=1234\nfull avg10=99.00 avg60=0.00 avg300=0.00 total=1\n")
        };
        assert_eq!(
            parse_linux_psi_memory(&psi("0.00")),
            Some(MemoryPressureLevel::Nominal)
        );
        assert_eq!(
            parse_linux_psi_memory(&psi("9.99")),
            Some(MemoryPressureLevel::Nominal)
        );
        assert_eq!(
            parse_linux_psi_memory(&psi("10.00")),
            Some(MemoryPressureLevel::Warning)
        );
        assert_eq!(
            parse_linux_psi_memory(&psi("39.99")),
            Some(MemoryPressureLevel::Warning)
        );
        assert_eq!(
            parse_linux_psi_memory(&psi("40.00")),
            Some(MemoryPressureLevel::Critical)
        );
        assert_eq!(
            parse_linux_psi_memory(&psi("88.10")),
            Some(MemoryPressureLevel::Critical)
        );
        // The `full` line never stands in for a missing `some` line.
        assert_eq!(
            parse_linux_psi_memory("full avg10=99.00 avg60=0.00 avg300=0.00 total=1\n"),
            None
        );
        assert_eq!(parse_linux_psi_memory(&psi("garbage")), None);
        assert_eq!(parse_linux_psi_memory(&psi("-1.0")), None);
        assert_eq!(parse_linux_psi_memory(&psi("NaN")), None);
        assert_eq!(parse_linux_psi_memory(""), None);
    }

    #[test]
    fn macos_and_windows_pressure_levels_map_their_native_scales() {
        assert_eq!(macos_pressure_level(1), Some(MemoryPressureLevel::Nominal));
        assert_eq!(macos_pressure_level(2), Some(MemoryPressureLevel::Warning));
        assert_eq!(macos_pressure_level(4), Some(MemoryPressureLevel::Critical));
        for unknown in [0, 3, 8] {
            assert_eq!(macos_pressure_level(unknown), None, "level {unknown}");
        }
        assert_eq!(
            windows_pressure_level(0),
            Some(MemoryPressureLevel::Nominal)
        );
        assert_eq!(
            windows_pressure_level(74),
            Some(MemoryPressureLevel::Nominal)
        );
        assert_eq!(
            windows_pressure_level(75),
            Some(MemoryPressureLevel::Warning)
        );
        assert_eq!(
            windows_pressure_level(89),
            Some(MemoryPressureLevel::Warning)
        );
        assert_eq!(
            windows_pressure_level(90),
            Some(MemoryPressureLevel::Critical)
        );
        assert_eq!(
            windows_pressure_level(100),
            Some(MemoryPressureLevel::Critical)
        );
        assert_eq!(windows_pressure_level(101), None);
    }

    #[test]
    fn a_host_without_a_pressure_reading_names_the_gap_instead_of_reporting_nominal() {
        let sampler = ResourceSampler::new();
        let reading = |memory_pressure| PlatformReading {
            counters: None,
            memory: MemoryReading::default(),
            memory_pressure,
            load_average_1m: None,
            uptime_seconds: None,
            disk: (None, None),
            processes: None,
            process_cpu: false,
        };
        // A kernel without PSI: `parse_linux_psi_memory` never ran, so nothing was read.
        let missing = sampler.sample_reading(&[], reading(None));
        assert_eq!(missing.memory_pressure, None);
        assert!(missing
            .unavailable
            .iter()
            .any(|name| name == MEMORY_PRESSURE_UNAVAILABLE));
        let wire = serde_json::to_value(&missing).unwrap();
        assert!(
            wire.get("memoryPressure").is_none(),
            "an absent level stays off the wire"
        );
        assert!(wire.get("cpuIdleRatio").is_none());

        let critical = sampler.sample_reading(&[], reading(Some(MemoryPressureLevel::Critical)));
        assert_eq!(
            critical.memory_pressure,
            Some(MemoryPressureLevel::Critical)
        );
        assert!(!critical
            .unavailable
            .iter()
            .any(|name| name == MEMORY_PRESSURE_UNAVAILABLE));
        let wire = serde_json::to_value(&critical).unwrap();
        assert_eq!(wire["memoryPressure"], "Critical");

        // An older peer's snapshot without the additive fields still parses.
        let mut older = wire.clone();
        older.as_object_mut().unwrap().remove("memoryPressure");
        let parsed: HostResourceSnapshot = serde_json::from_value(older).unwrap();
        assert_eq!(parsed.memory_pressure, None);
        assert_eq!(parsed.cpu_idle_ratio, None);
    }

    #[test]
    fn idle_ratio_is_the_clamped_complement_of_utilization() {
        assert!((cpu_idle_ratio(0.25) - 0.75).abs() < 1e-6);
        assert_eq!(cpu_idle_ratio(0.0), 1.0);
        assert_eq!(cpu_idle_ratio(1.5), 0.0);
    }

    const PID_STAT: &str = "4242 (tmux: server (1)) S 4241 4242 4242 0 -1 4194560 300 0 0 0 150 50 0 0 20 0 1 0 9000 123456789 2048 18446744073709551615 1 1 0 0 0 0 0 4096 0 0 0 17 3 0 0 0 0 0";

    #[test]
    fn proc_pid_stat_counts_fields_from_the_last_parenthesis() {
        let stat = parse_proc_pid_stat(PID_STAT).unwrap();
        assert_eq!(
            stat,
            ProcPidStat {
                pid: 4242,
                parent: 4241,
                name: "tmux: server (1)".to_string(),
                cpu_ticks: 200,
                start_ticks: 9_000,
                rss_pages: 2_048
            }
        );
        let row = stat.to_row(100, 4096, 10_000);
        assert_eq!(row.resident_bytes, 2_048 * 4096);
        assert_eq!(row.cpu_time_ns, Some(2_000_000_000));
        assert!(
            (row.cpu_percent - 20.0).abs() < 0.001,
            "200 ticks over 1000: {}",
            row.cpu_percent
        );
    }

    #[test]
    fn proc_pid_stat_rejects_a_line_missing_fields_instead_of_defaulting() {
        let truncated = "4242 (sh) S 4241 4242 4242 0 -1 4194560 300 0 0 0 150 50";
        assert_eq!(parse_proc_pid_stat(truncated), None);
        assert_eq!(parse_proc_pid_stat("4242 (sh) S"), None);
        assert_eq!(parse_proc_pid_stat("garbage"), None);
        assert_eq!(parse_proc_pid_stat(""), None);
        let non_numeric = PID_STAT.replace(" 2048 ", " lots ");
        assert_eq!(parse_proc_pid_stat(&non_numeric), None);
    }

    #[test]
    fn a_process_started_this_tick_reports_no_lifetime_cpu() {
        assert_eq!(lifetime_cpu_percent(5, 0), 0.0);
        let stat = parse_proc_pid_stat(PID_STAT).unwrap();
        assert_eq!(
            stat.to_row(100, 4096, 1).cpu_percent,
            0.0,
            "uptime before start saturates"
        );
    }

    #[test]
    fn host_counters_from_mach_ticks_and_windows_times() {
        let counters = cpu_counters_from_ticks(&[100, 50, 800, 50]).unwrap();
        assert_eq!(
            counters,
            CpuCounters {
                total: 1_000,
                idle: 800
            }
        );
        assert_eq!(cpu_counters_from_ticks(&[100, 50]), None);
        let windows = windows_cpu_counters(700, 900, 100);
        assert_eq!(
            windows,
            CpuCounters {
                total: 1_000,
                idle: 700
            },
            "kernel time includes idle"
        );
    }

    #[test]
    fn windows_memory_status_maps_to_used_bytes_and_saturates() {
        let reading = windows_memory(16_000, 6_000, 20_000, 15_000);
        assert_eq!(reading.used_bytes, Some(10_000));
        assert_eq!(reading.swap_used_bytes, Some(5_000));
        assert_eq!(windows_memory(100, 200, 0, 0).used_bytes, Some(0));
    }

    fn timed_row(pid: u32, cpu_percent: f32, cpu_time_ns: u64) -> ProcessRow {
        ProcessRow {
            pid,
            parent: 1,
            name: format!("proc-{pid}"),
            started_at: Some(1_000),
            resident_bytes: 0,
            cpu_percent,
            cpu_time_ns: Some(cpu_time_ns),
            metrics_readable: true,
        }
    }

    #[test]
    fn process_cpu_is_the_rate_since_the_previous_sample() {
        let mut state = SampleState::default();
        let start = Instant::now();
        let mut first = vec![
            timed_row(10, 3.0, 1_000_000_000),
            timed_row(11, 7.0, 5_000_000_000),
        ];
        apply_process_cpu_deltas(&mut state, &mut first, start);
        assert_eq!(
            first[0].cpu_percent, 3.0,
            "first sight keeps the lifetime average"
        );

        // 10: +500ms over 1s; 11: CPU time went backwards, so the pid was reused.
        let mut second = vec![timed_row(10, 3.0, 1_500_000_000), timed_row(11, 9.0, 1_000)];
        apply_process_cpu_deltas(&mut state, &mut second, start + Duration::from_secs(1));
        assert!(
            (second[0].cpu_percent - 50.0).abs() < 0.001,
            "got {}",
            second[0].cpu_percent
        );
        assert_eq!(second[1].cpu_percent, 9.0);

        // Too soon after the baseline: repeat the last rate and keep the baseline.
        let mut third = vec![timed_row(10, 3.0, 1_600_000_000)];
        apply_process_cpu_deltas(&mut state, &mut third, start + Duration::from_millis(1_100));
        assert!((third[0].cpu_percent - 50.0).abs() < 0.001);
        assert_eq!(
            state.processes_sampled_at,
            Some(start + Duration::from_secs(1))
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[test]
    fn platform_reading_sees_this_process_and_the_host_memory() {
        let reading = platform::read(&std::env::temp_dir(), true);
        assert!(reading.memory.total_bytes.is_some_and(|total| total > 0));
        assert!(reading.memory.used_bytes.is_some_and(|used| used > 0));
        assert!(reading.counters.is_some());
        assert!(reading.disk.0.is_some_and(|total| total > 0));
        let rows = reading.processes.expect("process table");
        let own = rows
            .iter()
            .find(|row| row.pid == std::process::id())
            .expect("own pid listed");
        assert!(own.resident_bytes > 0);
        assert!(!own.name.is_empty(), "own process name populated");
        #[cfg(unix)]
        assert_eq!(
            own.parent,
            std::os::unix::process::parent_id(),
            "parent link of this process"
        );
    }

    #[test]
    fn process_cpu_delta_resets_when_started_at_changes_for_reused_pid() {
        let mut state = SampleState::default();
        let start = Instant::now();
        let mut first = vec![timed_row(42, 2.0, 1_000_000_000)];
        apply_process_cpu_deltas(&mut state, &mut first, start);

        let mut reused = vec![ProcessRow {
            started_at: Some(9_999),
            ..timed_row(42, 4.5, 2_000_000_000)
        }];
        apply_process_cpu_deltas(&mut state, &mut reused, start + Duration::from_secs(1));
        assert_eq!(
            reused[0].cpu_percent, 4.5,
            "a reused pid with a different start time must keep its lifetime average"
        );
    }

    #[test]
    fn sample_processes_attributes_sessions_sorts_truncates_and_marks_protected() {
        let sampler = ResourceSampler::new();
        let table = rows(&[
            (1, 0, 100, 0.1),
            (100, 1, 1000, 1.0),
            (101, 100, 3000, 4.0),
            (102, 101, 500, 0.5),
            (500, 1, 5000, 0.2),
            (501, 1, 5000, 8.0),
        ]);
        let all = sampler.sample_processes_from(
            &probes(),
            None,
            &[500],
            Some(table.clone()),
            true,
            100,
            false,
        );
        assert_eq!(all.total_count, 6);
        assert!(!all.truncated);
        assert_eq!(
            all.processes.iter().map(|p| p.pid).collect::<Vec<_>>(),
            vec![501, 500, 101, 100, 102, 1]
        );
        assert!(all.processes.iter().find(|p| p.pid == 1).unwrap().protected);
        assert!(
            all.processes
                .iter()
                .find(|p| p.pid == 100)
                .unwrap()
                .protected
        );
        assert!(
            all.processes
                .iter()
                .find(|p| p.pid == 500)
                .unwrap()
                .protected
        );
        assert!(
            !all.processes
                .iter()
                .find(|p| p.pid == 501)
                .unwrap()
                .protected
        );
        assert_eq!(
            all.processes
                .iter()
                .find(|p| p.pid == 102)
                .unwrap()
                .session_id
                .as_deref(),
            Some("s1")
        );
        assert_eq!(
            all.processes
                .iter()
                .find(|p| p.pid == 501)
                .unwrap()
                .session_id,
            None
        );

        let filtered = sampler.sample_processes_from(
            &probes(),
            Some("s1"),
            &[],
            Some(table),
            true,
            9999,
            false,
        );
        assert_eq!(
            filtered.processes.iter().map(|p| p.pid).collect::<Vec<_>>(),
            vec![101, 100, 102]
        );

        let many: Vec<ProcessRow> = (10..=(10 + MAX_REPORTED_PROCESSES as u32 + 25))
            .map(|pid| ProcessRow {
                pid,
                parent: 1,
                name: format!("p-{pid}"),
                started_at: Some(1),
                resident_bytes: u64::from(pid) * 1024,
                cpu_percent: 0.0,
                cpu_time_ns: None,
                metrics_readable: true,
            })
            .collect();
        let capped = sampler.sample_processes_from(&[], None, &[], Some(many), true, 9999, false);
        assert!(capped.truncated);
        assert_eq!(capped.processes.len(), MAX_REPORTED_PROCESSES);
        assert_eq!(capped.total_count as usize, MAX_REPORTED_PROCESSES + 26);
    }

    #[test]
    fn kill_process_refuses_invalid_and_protected_pids() {
        assert_eq!(
            kill_process(0, None, &[]),
            Err(KillProcessError::InvalidPid { pid: 0 })
        );
        assert_eq!(
            kill_process(u32::MAX, None, &[]),
            Err(KillProcessError::InvalidPid { pid: u32::MAX })
        );
        assert!(matches!(
            kill_process(1, None, &[]),
            Err(KillProcessError::Protected { pid: 1, .. })
        ));
        let own = std::process::id();
        assert!(matches!(
            kill_process(own, None, &[]),
            Err(KillProcessError::Protected { pid, reason: "ferryx-daemon" }) if pid == own
        ));
        assert!(matches!(
            kill_process(424242, None, &[424242]),
            Err(KillProcessError::Protected {
                pid: 424242,
                reason: "ferryx-client"
            })
        ));
        assert_eq!(
            is_protected_pid_for_platform(4, 999, &[], true),
            Some("system")
        );
        assert_eq!(is_protected_pid_for_platform(4, 999, &[], false), None);
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[test]
    fn kill_process_verifies_identity_and_force_kills_spawned_child() {
        let mut child = if cfg!(windows) {
            std::process::Command::new("powershell")
                .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 60"])
                .spawn()
                .expect("spawn child")
        } else {
            std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .expect("spawn child")
        };
        let pid = child.id();
        let sampler = ResourceSampler::new();
        // Attribute the spawned child to a probe session so the test stays deterministic even on
        // hosts running >1,000 higher-RSS processes.
        let probe = SessionProbe {
            session_id: "test-kill-child".to_string(),
            worktree_path: None,
            pid: Some(pid),
        };
        let snapshot = sampler.sample_processes(&[probe], Some("test-kill-child"), &[]);
        // Verify JSON always includes `"unavailable": []` (never omitted when empty).
        let encoded = serde_json::to_value(&snapshot).unwrap();
        assert!(encoded["unavailable"].is_array());
        let entry = snapshot
            .processes
            .iter()
            .find(|proc_info| proc_info.pid == pid)
            .expect("spawned child must appear in process snapshot");
        assert!(!entry.name.is_empty());
        assert!(!entry.protected);
        let started_at = entry
            .started_at
            .expect("spawned child must have started_at");
        // Must fit losslessly in IEEE-754 JS Number.MAX_SAFE_INTEGER (2^53 - 1).
        assert!(started_at <= 9_007_199_254_740_991);

        assert_eq!(
            kill_process(pid, Some(started_at.wrapping_add(1)), &[]),
            Err(KillProcessError::IdentityMismatch { pid })
        );
        assert!(child.try_wait().unwrap().is_none());

        kill_process(pid, Some(started_at), &[]).expect("kill with matching started_at succeeds");
        let status = child.wait().expect("reap killed child");
        assert!(!status.success());

        assert_eq!(
            kill_process(pid, Some(started_at), &[]),
            Err(KillProcessError::NotFound { pid })
        );
    }
}
