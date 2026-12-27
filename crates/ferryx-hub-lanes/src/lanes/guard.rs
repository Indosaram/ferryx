//! Admission gate for launching another lane pane on this machine. The metrics come from the
//! daemon's shared resource sampler (installed with [`install_resource_source`]); the load
//! average is never read. Without an installed source (the standalone `ferryx-cli mcp`
//! process) memory and disk are read directly and CPU is unknown.

use std::sync::OnceLock;

use super::placement::{MemoryPressure, ResourceSample};

/// Refusal threshold for [`HostLoad::load`], the busy share of all cores in percent. Above
/// 100, so CPU alone never refuses a lane by default: the lane budget and the memory and disk
/// floors do.
pub const DEFAULT_LOAD_ALERT: f64 = 150.0;
pub const DEFAULT_LOAD_OK: f64 = 80.0;
pub const DEFAULT_MEM_FREE_MIN_PCT: u32 = 20;
pub const DEFAULT_DISK_FREE_MIN_GB: u64 = 50;
pub const DEFAULT_LANES_MAX: u64 = 6;
/// Build lanes (see [`mentions_build`]) that may work on this machine at once. 14 concurrent
/// cargo builds drove the hub host to a load of 194 (2026-12 audit).
pub const DEFAULT_BUILD_LANES_MAX: u64 = 2;
pub const MAX_BUILD_LANES_KEY: &str = "FERRYX_HUB_MAX_BUILD_LANES";
/// Code of a build lane kept queued because the machine already runs its limit of build lanes.
pub const BUILD_LANES_FULL: &str = "BUILD_LANES_FULL";
const BYTES_PER_GIB: u64 = 1_073_741_824;

#[derive(Debug, Clone, PartialEq)]
pub struct GuardThresholds {
    pub load_alert: f64,
    pub mem_free_min_pct: u32,
    pub disk_free_min_gb: u64,
    pub lanes_max: u64,
    /// Working build lanes this machine runs at most; 0 turns the limit off.
    pub build_lanes_max: u64,
}

impl Default for GuardThresholds {
    fn default() -> Self {
        Self::from_env()
    }
}

impl GuardThresholds {
    pub fn from_env() -> Self {
        Self {
            load_alert: env_f64(
                "FERRYX_HUB_GUARD_LOAD_ALERT",
                "OMON_GUARD_LOAD_ALERT",
                DEFAULT_LOAD_ALERT,
            ),
            mem_free_min_pct: env_u32(
                "FERRYX_HUB_GUARD_MEM_FREE_MIN_PCT",
                "OMON_GUARD_MEM_FREE_MIN_PCT",
                DEFAULT_MEM_FREE_MIN_PCT,
            ),
            disk_free_min_gb: env_u64(
                "FERRYX_HUB_GUARD_DISK_FREE_MIN_GB",
                "OMON_GUARD_DISK_FREE_MIN_GB",
                DEFAULT_DISK_FREE_MIN_GB,
            ),
            lanes_max: env_u64(
                "FERRYX_HUB_GUARD_LANES_MAX",
                "OMON_GUARD_LANES_MAX",
                DEFAULT_LANES_MAX,
            ),
            build_lanes_max: crate::hub_env::var(MAX_BUILD_LANES_KEY)
                .ok()
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(DEFAULT_BUILD_LANES_MAX),
        }
    }
}

/// Whether a lane's task text runs a heavy build or compile-bound suite:
/// `cargo`, `rustc`, `xcodebuild`, `vitest`, `tsc`, `bun|pnpm|yarn [run] build`,
/// `npm run build`, `swift build|test`, or `docker [compose] build`. Light test runners
/// (`bun test`, `pytest`) take no slot.
pub fn mentions_build(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
        .collect();
    words.iter().enumerate().any(|(at, word)| match *word {
        "cargo" | "rustc" | "xcodebuild" | "vitest" | "tsc" => true,
        "bun" | "pnpm" | "yarn" => match words.get(at + 1) {
            Some(&"build") => true,
            Some(&"run") => words.get(at + 2) == Some(&"build"),
            _ => false,
        },
        "npm" => words.get(at + 1) == Some(&"run") && words.get(at + 2) == Some(&"build"),
        "swift" => matches!(words.get(at + 1), Some(&"build" | &"test")),
        "docker" => match words.get(at + 1) {
            Some(&"build") => true,
            Some(&"compose") => words.get(at + 2) == Some(&"build"),
            _ => false,
        },
        _ => false,
    })
}

/// Minimum free GiB required to allow more than one concurrent heavy build lane.
pub const HEAVY_SLOT_SPARE_GB_FLOOR: u64 = 4;

/// Effective concurrent build-lane cap adjusted for live memory pressure and free GiB.
///
/// - `configured == 0` disables the limit and always returns `0`.
/// - `MemoryPressure::Critical` throttles to `0` (refuse new heavy build launches).
/// - `MemoryPressure::Warning` or fewer than [`HEAVY_SLOT_SPARE_GB_FLOOR`] free GiB
///   throttles to at most `1` concurrent build lane.
pub fn effective_build_lanes_max(configured: u64, sample: Option<&ResourceSample>) -> u64 {
    if configured == 0 {
        return 0;
    }
    let Some(sample) = sample else {
        return configured;
    };
    if sample.memory_pressure == Some(MemoryPressure::Critical) {
        return 0;
    }
    if sample.memory_pressure == Some(MemoryPressure::Warning) {
        return configured.min(1);
    }
    if let (Some(total), Some(used)) = (sample.memory_total_bytes, sample.memory_used_bytes) {
        let free_gb = total.saturating_sub(used) / BYTES_PER_GIB;
        if free_gb < HEAVY_SLOT_SPARE_GB_FLOOR {
            return configured.min(1);
        }
    }
    configured
}

/// [`effective_build_lanes_max`] for this machine now. The daemon's sampler blocks, so it runs off
/// the async workers. Without a reading the configured limit stands.
pub async fn build_lanes_cap(configured: u64) -> u64 {
    let read = crate::running_bot::spawn_blocking(move || {
        let sample = RESOURCE_SOURCE.get().and_then(|source| source());
        effective_build_lanes_max(configured, sample.as_ref())
    });
    match read.await {
        Ok(cap) => cap,
        Err(error) => {
            tracing::warn!(%error, "host memory sampling failed; the configured build lane limit stands");
            configured
        }
    }
}

/// Whether the lane's title or brief file names a build. An unreadable brief names none.
pub async fn lane_mentions_build(title: &str, brief_path: &str) -> bool {
    if mentions_build(title) {
        return true;
    }
    let path = brief_path.trim();
    !path.is_empty()
        && tokio::fs::read_to_string(path)
            .await
            .is_ok_and(|brief| mentions_build(&brief))
}

/// Held from counting this machine's build lanes until the launch is recorded (a legacy lane in
/// `working`, a supervisor goal claimed), so two concurrent launches cannot both see a free slot.
pub async fn build_launch_slot() -> tokio::sync::MutexGuard<'static, ()> {
    static SLOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    SLOT.lock().await
}

/// Build lanes working on this machine: legacy lanes in `working` with no remote host, and, when
/// `local_host_id` is known, supervisor goals bound to it in a running state whose lane or latest
/// instruction names a build. A lane on a paired host is never counted.
pub async fn working_build_lanes(
    pool: &sqlx::SqlitePool,
    local_host_id: Option<&str>,
) -> crate::error::Result<u64> {
    let mut lanes: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT title, brief_path, '' FROM lanes
          WHERE status = 'working' AND (host_id IS NULL OR host_id = '')
            AND NOT EXISTS (SELECT 1 FROM supervisor_goals g WHERE g.lane_key = lanes.key)",
    )
    .fetch_all(pool)
    .await?;
    if let Some(host) = local_host_id {
        lanes.extend(
            sqlx::query_as::<_, (String, String, String)>(
                "SELECT l.title, l.brief_path,
                        COALESCE((SELECT d.instruction FROM supervisor_dispatches d
                                   WHERE d.goal_id = g.goal_id ORDER BY d.id DESC LIMIT 1), '')
                   FROM supervisor_goals g
                   JOIN supervisor_execution_bindings b ON b.goal_id = g.goal_id
                   JOIN lanes l ON l.key = g.lane_key
                  WHERE b.host_id = ?
                    AND g.run_state IN ('dispatching','running','waiting_children','waiting_event','verifying')",
            )
            .bind(host)
            .fetch_all(pool)
            .await?,
        );
    }
    let mut count = 0;
    for (title, brief_path, instruction) in lanes {
        if mentions_build(&instruction) || lane_mentions_build(&title, &brief_path).await {
            count += 1;
        }
    }
    Ok(count)
}

/// Records (or with `None` clears) why a lane is still queued, for status and chat views.
pub async fn set_queued_reason(
    pool: &sqlx::SqlitePool,
    key: &str,
    reason: Option<&str>,
) -> crate::error::Result<()> {
    sqlx::query("UPDATE lanes SET queued_reason = ? WHERE key = ? AND queued_reason IS NOT ?")
        .bind(reason)
        .bind(key)
        .bind(reason)
        .execute(pool)
        .await?;
    Ok(())
}

/// The hold detail of a build lane kept queued at the limit. A `cap` below the `configured` limit
/// came from memory pressure, so the detail names that and not the setting.
pub fn build_lanes_full(key: &str, working: u64, cap: u64, configured: u64) -> String {
    if cap < configured {
        return format!(
            "{BUILD_LANES_FULL}: lane {key} stays queued: this machine is low on memory, so {cap} of its {configured} build lanes may work until memory frees up; {working} work now"
        );
    }
    format!(
        "{BUILD_LANES_FULL}: lane {key} stays queued: {working} build lanes already work on this machine, the limit is {cap} ({MAX_BUILD_LANES_KEY})"
    )
}

fn env_f64(primary: &str, legacy: &str, default: f64) -> f64 {
    crate::hub_env::var(primary)
        .or_else(|_| crate::hub_env::var(legacy))
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn env_u32(primary: &str, legacy: &str, default: u32) -> u32 {
    env_f64(primary, legacy, f64::from(default)) as u32
}

fn env_u64(primary: &str, legacy: &str, default: u64) -> u64 {
    env_f64(primary, legacy, default as f64) as u64
}

/// This machine's resource reading, as the daemon's shared sampler takes it. Blocking.
pub type ResourceSource = Box<dyn Fn() -> Option<ResourceSample> + Send + Sync>;

static RESOURCE_SOURCE: OnceLock<ResourceSource> = OnceLock::new();

/// Installs the daemon's sampler as the gate's reading. The first install wins; a later one
/// returns false and changes nothing.
pub fn install_resource_source(source: ResourceSource) -> bool {
    RESOURCE_SOURCE.set(source).is_ok()
}

#[derive(Debug, Clone, Copy)]
pub struct HostLoad {
    /// Busy share of all cores in percent (`(1 - cpu_idle_ratio) * 100`), `0` when unknown.
    pub load: f64,
    pub mem_free_pct: u32,
    /// Free GiB on the runtime volume.
    pub disk_free_gb: u64,
    pub active_lanes: u64,
}

impl HostLoad {
    /// Samples through the installed resource source, else directly. A metric that cannot be
    /// read admits, so a missing reading does not stall lanes.
    pub fn sample(active_lanes: u64) -> Self {
        match RESOURCE_SOURCE.get().and_then(|source| source()) {
            Some(sample) => Self::from_sample(&sample, active_lanes),
            None => Self {
                load: 0.0,
                mem_free_pct: read_mem_free_pct().unwrap_or(100),
                disk_free_gb: read_disk_free_gb().unwrap_or(u64::MAX),
                active_lanes,
            },
        }
    }

    /// The gate's view of one resource sample. `Critical` memory pressure is no free memory
    /// whatever the byte counts say, so it refuses under any memory floor.
    pub fn from_sample(sample: &ResourceSample, active_lanes: u64) -> Self {
        let mem_free_pct = if sample.memory_pressure == Some(MemoryPressure::Critical) {
            0
        } else {
            sample.memory_free_pct().unwrap_or(100)
        };
        Self {
            load: sample.idle_ratio().map_or(0.0, |idle| (1.0 - idle) * 100.0),
            mem_free_pct,
            disk_free_gb: sample
                .disk_free_bytes
                .map_or(u64::MAX, |free| free / BYTES_PER_GIB),
            active_lanes,
        }
    }

    pub fn admit(self, thresholds: &GuardThresholds) -> bool {
        self.active_lanes < thresholds.lanes_max
            && self.load < thresholds.load_alert
            && self.mem_free_pct >= thresholds.mem_free_min_pct
            && self.disk_free_gb >= thresholds.disk_free_min_gb
    }
}

pub fn parse_meminfo(text: &str) -> Option<u32> {
    let mut total = None;
    let mut available = None;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        let Some(value) = parts.next().and_then(|value| value.parse::<u64>().ok()) else {
            continue;
        };
        match key {
            "MemTotal:" => total = Some(value),
            "MemAvailable:" => available = Some(value),
            _ => {}
        }
    }
    let (total, available) = (total?, available?);
    if total == 0 {
        return None;
    }
    Some(((available.saturating_mul(100)) / total) as u32)
}

fn read_mem_free_pct() -> Option<u32> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    parse_meminfo(&text)
}

fn read_disk_free_gb() -> Option<u64> {
    let path = std::ffi::CString::new("/").ok()?;
    let (_total, free) = crate::runtime_signals::disk_sample(&path)?;
    Some(free / BYTES_PER_GIB)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thresholds() -> GuardThresholds {
        GuardThresholds {
            load_alert: 10.0,
            mem_free_min_pct: 20,
            disk_free_min_gb: 5,
            lanes_max: 2,
            build_lanes_max: 2,
        }
    }

    #[test]
    fn build_commands_are_recognised_and_other_text_is_not() {
        for text in [
            "cargo build --release",
            "Run `cargo test -p ferryx-hub`",
            "rustc main.rs",
            "bun build ./src/index.ts",
            "then BUN RUN BUILD",
            "빌드: cargo clippy",
            "pnpm build",
            "pnpm run build",
            "npm run build",
            "yarn build",
            "npx vitest run",
            "xcodebuild -scheme Ferryx",
            "swift test",
            "docker compose build",
            "tsc --noEmit",
        ] {
            assert!(mentions_build(text), "{text}");
        }
        for text in [
            "write the docs",
            "bun test",
            "cargoship lane",
            "rebuild the index",
            "pytest tests/",
            "docker ps",
            "go build the landing page",
            "swift response",
            "",
        ] {
            assert!(!mentions_build(text), "{text}");
        }
    }

    #[test]
    fn effective_build_lanes_max_throttles_on_memory_pressure_and_low_spare_ram() {
        assert_eq!(effective_build_lanes_max(0, Some(&sample())), 0);
        assert_eq!(effective_build_lanes_max(2, None), 2);
        assert_eq!(effective_build_lanes_max(2, Some(&sample())), 2);

        let warning = ResourceSample {
            memory_pressure: Some(MemoryPressure::Warning),
            ..sample()
        };
        assert_eq!(effective_build_lanes_max(3, Some(&warning)), 1);

        let critical = ResourceSample {
            memory_pressure: Some(MemoryPressure::Critical),
            ..sample()
        };
        assert_eq!(effective_build_lanes_max(3, Some(&critical)), 0);

        let low_spare = ResourceSample {
            memory_total_bytes: Some(16 * BYTES_PER_GIB),
            memory_used_bytes: Some(13 * BYTES_PER_GIB),
            ..sample()
        };
        assert_eq!(effective_build_lanes_max(3, Some(&low_spare)), 1);
    }

    #[test]
    fn only_a_limit_held_by_the_setting_names_the_setting() {
        let configured = build_lanes_full("ledger", 2, 2, 2);
        assert!(configured.contains(MAX_BUILD_LANES_KEY), "{configured}");
        let low_memory = build_lanes_full("ledger", 0, 0, 2);
        assert!(low_memory.starts_with(BUILD_LANES_FULL), "{low_memory}");
        assert!(!low_memory.contains(MAX_BUILD_LANES_KEY), "{low_memory}");
    }

    #[test]
    fn a_full_lane_budget_or_a_hot_host_is_refused() {
        let thresholds = thresholds();
        let ok = HostLoad {
            load: 1.0,
            mem_free_pct: 40,
            disk_free_gb: 20,
            active_lanes: 1,
        };
        assert!(ok.admit(&thresholds));
        assert!(!HostLoad {
            active_lanes: 2,
            ..ok
        }
        .admit(&thresholds));
        assert!(!HostLoad { load: 10.0, ..ok }.admit(&thresholds));
        assert!(!HostLoad {
            mem_free_pct: 19,
            ..ok
        }
        .admit(&thresholds));
        assert!(!HostLoad {
            disk_free_gb: 4,
            ..ok
        }
        .admit(&thresholds));
    }

    fn sample() -> ResourceSample {
        ResourceSample {
            sampled_at_ms: 1,
            cpu_count: 8,
            cpu_idle_ratio: Some(0.95),
            load_average_1m: Some(99.0),
            memory_pressure: Some(MemoryPressure::Nominal),
            memory_total_bytes: Some(100 * BYTES_PER_GIB),
            memory_used_bytes: Some(40 * BYTES_PER_GIB),
            disk_free_bytes: Some(20 * BYTES_PER_GIB),
            ..ResourceSample::default()
        }
    }

    #[test]
    fn the_gate_reads_the_shared_resource_metrics_and_ignores_the_load_average() {
        let load = HostLoad::from_sample(&sample(), 1);
        assert!(
            (load.load - 5.0).abs() < 1e-9,
            "busy share, not the load average: {}",
            load.load
        );
        assert_eq!(load.mem_free_pct, 60);
        assert_eq!(load.disk_free_gb, 20);
        assert!(
            load.admit(&thresholds()),
            "a run queue of 99 with idle cores is admitted"
        );

        let critical = ResourceSample {
            memory_pressure: Some(MemoryPressure::Critical),
            ..sample()
        };
        assert_eq!(HostLoad::from_sample(&critical, 1).mem_free_pct, 0);
        assert!(!HostLoad::from_sample(&critical, 1).admit(&thresholds()));

        let low_disk = ResourceSample {
            disk_free_bytes: Some(4 * BYTES_PER_GIB),
            ..sample()
        };
        assert!(!HostLoad::from_sample(&low_disk, 1).admit(&thresholds()));

        let busy = ResourceSample {
            cpu_idle_ratio: Some(0.0),
            ..sample()
        };
        assert!(
            !HostLoad::from_sample(&busy, 1).admit(&thresholds()),
            "every core busy is over 10%"
        );
        assert!(
            HostLoad::from_sample(&busy, 1).admit(&GuardThresholds {
                load_alert: DEFAULT_LOAD_ALERT,
                ..thresholds()
            }),
            "by default CPU alone never refuses"
        );
    }

    #[test]
    fn unreadable_metrics_admit() {
        let blank = ResourceSample {
            sampled_at_ms: 1,
            cpu_count: 4,
            ..ResourceSample::default()
        };
        let load = HostLoad::from_sample(&blank, 0);
        assert_eq!(load.load, 0.0);
        assert_eq!(load.mem_free_pct, 100);
        assert_eq!(load.disk_free_gb, u64::MAX);
        assert!(load.admit(&thresholds()));
    }

    #[test]
    fn meminfo_parser_reads_available_memory() {
        let meminfo = "MemTotal: 1000 kB\nMemAvailable: 250 kB\n";
        assert_eq!(parse_meminfo(meminfo), Some(25));
        assert_eq!(parse_meminfo("MemTotal: 0 kB\nMemAvailable: 0 kB\n"), None);
        let sample = HostLoad::sample(0);
        assert!(sample.mem_free_pct <= 100);
    }
}
