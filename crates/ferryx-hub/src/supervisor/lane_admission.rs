//! Resource admission before a supervisor lane launches a new worker pane.
//!
//! A lane launch creates a worktree and starts a coding agent; on a machine that is already
//! short of disk or memory, or already runs many agents, that launch degrades every pane on it.
//! The bar (Dori, Cataly): free disk on the worktree's volume at least
//! [`DEFAULT_MIN_FREE_DISK_GB`] GB, free memory at least [`DEFAULT_MIN_FREE_MEMORY_PERCENT`] %
//! of the machine's, and fewer than [`DEFAULT_MAX_LIVE_AGENT_PANES`] live agent panes. Each
//! bound is a hub setting ([`crate::hub_env::var`]):
//!
//! - `FERRYX_HUB_LANE_MIN_FREE_DISK_GB` (whole GB, 0 turns the disk bound off),
//! - `FERRYX_HUB_LANE_MIN_FREE_MEMORY_PERCENT` (0-100, 0 turns it off),
//! - `FERRYX_HUB_LANE_MAX_AGENT_PANES` (0 turns it off).
//!
//! An unreadable setting keeps its default. A reading this host could not take is never
//! guessed: an enabled bound whose reading is unknown holds the launch ([`LANE_RESOURCES_UNKNOWN`]),
//! exactly like a reading below its bound ([`LANE_RESOURCES_LOW`]). The readings come from a
//! [`ResourceProbe`] the daemon wires (its platform sampler runs on a blocking thread); the
//! decision here is pure, so it is tested with injected readings.
use async_trait::async_trait;

/// A launch held because a reading is below its bound.
pub const LANE_RESOURCES_LOW: &str = "LANE_RESOURCES_LOW";
/// A launch held because a bound could not be checked: its reading is unknown on this host.
pub const LANE_RESOURCES_UNKNOWN: &str = "LANE_RESOURCES_UNKNOWN";

pub const DEFAULT_MIN_FREE_DISK_GB: u64 = 50;
pub const DEFAULT_MIN_FREE_MEMORY_PERCENT: u64 = 20;
pub const DEFAULT_MAX_LIVE_AGENT_PANES: u64 = 20;

pub const MIN_FREE_DISK_GB_KEY: &str = "FERRYX_HUB_LANE_MIN_FREE_DISK_GB";
pub const MIN_FREE_MEMORY_PERCENT_KEY: &str = "FERRYX_HUB_LANE_MIN_FREE_MEMORY_PERCENT";
pub const MAX_AGENT_PANES_KEY: &str = "FERRYX_HUB_LANE_MAX_AGENT_PANES";

const GB: u64 = 1_000_000_000;

/// The bounds a lane launch must meet. A zero bound is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionLimits {
    pub min_free_disk_bytes: u64,
    pub min_free_memory_percent: u64,
    /// Live agent panes must stay below this.
    pub max_live_agent_panes: u64,
}

impl Default for AdmissionLimits {
    fn default() -> Self {
        Self {
            min_free_disk_bytes: DEFAULT_MIN_FREE_DISK_GB * GB,
            min_free_memory_percent: DEFAULT_MIN_FREE_MEMORY_PERCENT,
            max_live_agent_panes: DEFAULT_MAX_LIVE_AGENT_PANES,
        }
    }
}

impl AdmissionLimits {
    /// The bounds from the hub settings.
    pub fn from_settings() -> Self {
        Self::from_lookup(|key| crate::hub_env::var(key).ok())
    }

    /// The bounds from `lookup`: a missing or unreadable value keeps its default, and a memory
    /// percentage above 100 is 100.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let read = |key: &str| lookup(key).and_then(|value| value.trim().parse::<u64>().ok());
        let defaults = Self::default();
        Self {
            min_free_disk_bytes: read(MIN_FREE_DISK_GB_KEY)
                .map_or(defaults.min_free_disk_bytes, |gb| gb.saturating_mul(GB)),
            min_free_memory_percent: read(MIN_FREE_MEMORY_PERCENT_KEY)
                .map_or(defaults.min_free_memory_percent, |percent| percent.min(100)),
            max_live_agent_panes: read(MAX_AGENT_PANES_KEY)
                .unwrap_or(defaults.max_live_agent_panes),
        }
    }
}

/// What the host reads now. `None` is a reading this host could not take.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostReadings {
    /// Free space available to this user on the volume of the lane's directory.
    pub disk_free_bytes: Option<u64>,
    pub memory_total_bytes: Option<u64>,
    /// Memory a new workload could claim (Linux `MemAvailable`, macOS free + inactive +
    /// speculative pages, Windows free physical memory).
    pub memory_available_bytes: Option<u64>,
    /// Live panes that run a coding agent on this machine.
    pub live_agent_panes: Option<u64>,
}

/// Reads [`HostReadings`] for a launch in `cwd`. Never fails: what it cannot read is `None`.
#[async_trait]
pub trait ResourceProbe: Send + Sync {
    async fn read(&self, cwd: &str) -> HostReadings;
}

/// Readings fixed at construction, for tests and for a host that wants a launch decided by
/// known numbers.
#[derive(Debug, Clone, Copy, Default)]
pub struct FixedReadings(pub HostReadings);

#[async_trait]
impl ResourceProbe for FixedReadings {
    async fn read(&self, _cwd: &str) -> HostReadings {
        self.0
    }
}

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / GB as f64)
}

/// `Ok` when every enabled bound is met; otherwise the hold detail, naming each failed bound
/// with its reading. A bound that cannot be checked holds ([`LANE_RESOURCES_UNKNOWN`]); when
/// readings are both unknown and low, the low ones are named first ([`LANE_RESOURCES_LOW`]).
pub fn admit(limits: &AdmissionLimits, readings: &HostReadings, cwd: &str) -> Result<(), String> {
    let mut low = Vec::new();
    let mut unknown = Vec::new();
    if limits.min_free_disk_bytes > 0 {
        match readings.disk_free_bytes {
            Some(free) if free < limits.min_free_disk_bytes => low.push(format!(
                "free disk {} on the volume of {cwd} is below {}",
                gb(free),
                gb(limits.min_free_disk_bytes)
            )),
            Some(_) => {}
            None => unknown.push(format!("free disk on the volume of {cwd}")),
        }
    }
    if limits.min_free_memory_percent > 0 {
        match (readings.memory_available_bytes, readings.memory_total_bytes) {
            (Some(available), Some(total)) if total > 0 => {
                // Integer math: available/total < percent/100.
                if u128::from(available) * 100
                    < u128::from(total) * u128::from(limits.min_free_memory_percent)
                {
                    low.push(format!(
                        "free memory {} of {} ({}%) is below {}%",
                        gb(available),
                        gb(total),
                        u128::from(available) * 100 / u128::from(total),
                        limits.min_free_memory_percent
                    ));
                }
            }
            _ => unknown.push("free memory".to_owned()),
        }
    }
    if limits.max_live_agent_panes > 0 {
        match readings.live_agent_panes {
            Some(live) if live >= limits.max_live_agent_panes => low.push(format!(
                "{live} live agent panes reach the limit of {}",
                limits.max_live_agent_panes
            )),
            Some(_) => {}
            None => unknown.push("the live agent pane count".to_owned()),
        }
    }
    if !low.is_empty() {
        let mut detail = format!("{LANE_RESOURCES_LOW}: {}", low.join("; "));
        if !unknown.is_empty() {
            detail.push_str(&format!("; also unread: {}", unknown.join(", ")));
        }
        return Err(detail);
    }
    if !unknown.is_empty() {
        return Err(format!(
            "{LANE_RESOURCES_UNKNOWN}: {} could not be read on this host, so the lane was not launched",
            unknown.join(", ")
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plenty() -> HostReadings {
        HostReadings {
            disk_free_bytes: Some(200 * GB),
            memory_total_bytes: Some(64 * GB),
            memory_available_bytes: Some(32 * GB),
            live_agent_panes: Some(3),
        }
    }

    #[test]
    fn a_host_above_every_bound_admits() {
        assert_eq!(
            admit(&AdmissionLimits::default(), &plenty(), "/repo"),
            Ok(())
        );
    }

    #[test]
    fn each_bound_holds_at_its_edge() {
        let limits = AdmissionLimits::default();
        let disk = HostReadings {
            disk_free_bytes: Some(50 * GB - 1),
            ..plenty()
        };
        let detail = admit(&limits, &disk, "/repo").unwrap_err();
        assert!(detail.starts_with(LANE_RESOURCES_LOW), "{detail}");
        assert!(
            detail.contains("free disk") && detail.contains("/repo"),
            "{detail}"
        );
        assert_eq!(
            admit(
                &limits,
                &HostReadings {
                    disk_free_bytes: Some(50 * GB),
                    ..plenty()
                },
                "/repo"
            ),
            Ok(())
        );

        // 20% of 10 GB is 2 GB: just under holds, exactly 20% admits.
        let memory = |available| HostReadings {
            memory_total_bytes: Some(10 * GB),
            memory_available_bytes: Some(available),
            ..plenty()
        };
        let detail = admit(&limits, &memory(2 * GB - 1), "/repo").unwrap_err();
        assert!(
            detail.contains("free memory") && detail.contains("19%"),
            "{detail}"
        );
        assert_eq!(admit(&limits, &memory(2 * GB), "/repo"), Ok(()));

        let panes = |live| HostReadings {
            live_agent_panes: Some(live),
            ..plenty()
        };
        let detail = admit(&limits, &panes(20), "/repo").unwrap_err();
        assert!(detail.contains("20 live agent panes"), "{detail}");
        assert_eq!(admit(&limits, &panes(19), "/repo"), Ok(()));
    }

    #[test]
    fn an_unknown_reading_holds_and_is_named() {
        let limits = AdmissionLimits::default();
        for (readings, named) in [
            (
                HostReadings {
                    disk_free_bytes: None,
                    ..plenty()
                },
                "free disk",
            ),
            (
                HostReadings {
                    memory_total_bytes: None,
                    ..plenty()
                },
                "free memory",
            ),
            (
                HostReadings {
                    memory_total_bytes: Some(0),
                    ..plenty()
                },
                "free memory",
            ),
            (
                HostReadings {
                    memory_available_bytes: None,
                    ..plenty()
                },
                "free memory",
            ),
            (
                HostReadings {
                    live_agent_panes: None,
                    ..plenty()
                },
                "live agent pane count",
            ),
        ] {
            let detail = admit(&limits, &readings, "/repo").unwrap_err();
            assert!(detail.starts_with(LANE_RESOURCES_UNKNOWN), "{detail}");
            assert!(detail.contains(named), "{named}: {detail}");
        }
        // Nothing read at all holds; a low reading is named first.
        assert!(admit(&limits, &HostReadings::default(), "/repo")
            .unwrap_err()
            .starts_with(LANE_RESOURCES_UNKNOWN));
        let both = HostReadings {
            disk_free_bytes: Some(GB),
            live_agent_panes: None,
            ..plenty()
        };
        let detail = admit(&limits, &both, "/repo").unwrap_err();
        assert!(detail.starts_with(LANE_RESOURCES_LOW), "{detail}");
        assert!(
            detail.contains("also unread: the live agent pane count"),
            "{detail}"
        );
    }

    #[test]
    fn a_zero_bound_is_off_even_when_its_reading_is_unknown() {
        let limits = AdmissionLimits {
            min_free_disk_bytes: 0,
            min_free_memory_percent: 0,
            max_live_agent_panes: 0,
        };
        assert_eq!(admit(&limits, &HostReadings::default(), "/repo"), Ok(()));
    }

    #[test]
    fn settings_override_each_bound_and_bad_values_keep_the_default() {
        let limits = AdmissionLimits::from_lookup(|key| match key {
            MIN_FREE_DISK_GB_KEY => Some(" 10 ".into()),
            MIN_FREE_MEMORY_PERCENT_KEY => Some("150".into()),
            MAX_AGENT_PANES_KEY => Some("many".into()),
            _ => None,
        });
        assert_eq!(
            limits,
            AdmissionLimits {
                min_free_disk_bytes: 10 * GB,
                min_free_memory_percent: 100,
                max_live_agent_panes: DEFAULT_MAX_LIVE_AGENT_PANES,
            }
        );
        assert_eq!(
            AdmissionLimits::from_lookup(|_| None),
            AdmissionLimits::default()
        );
    }
}
