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

use serde::Deserialize;
use serde::Serialize;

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

/// Maximum number of host-wide processes returned in one snapshot.
pub const MAX_REPORTED_PROCESSES: usize = 1000;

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
pub fn truncate_process_list(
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

pub fn is_shell_wrapper(name: &str) -> bool {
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
