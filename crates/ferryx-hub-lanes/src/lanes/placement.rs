//! The resource sample a host reports of itself, read by the launch guard.
use serde::{Deserialize, Serialize};

/// The operating system's normalized memory pressure, as the daemon's sampler reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryPressure {
    Nominal,
    Warning,
    Critical,
}

/// The fields of a host's resource snapshot (`GET /api/v1/resources`, `AgentOp::HostResources`)
/// the hub reads. Unknown fields are ignored; a metric the host could not read is `None`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceSample {
    pub sampled_at_ms: u64,
    pub cpu_count: u32,
    #[serde(default)]
    pub cpu_idle_ratio: Option<f64>,
    /// An older host reports only utilization; its complement is the idle share.
    #[serde(default)]
    pub cpu_utilization: Option<f64>,
    /// Carried for display; never a guard input.
    #[serde(default)]
    pub load_average_1m: Option<f64>,
    #[serde(default)]
    pub memory_pressure: Option<MemoryPressure>,
    #[serde(default)]
    pub memory_total_bytes: Option<u64>,
    #[serde(default)]
    pub memory_used_bytes: Option<u64>,
    #[serde(default)]
    pub disk_free_bytes: Option<u64>,
    /// Cores a heavy workload window holds on the host.
    #[serde(default)]
    pub held_cores: f64,
}

impl ResourceSample {
    /// Idle CPU share, `0.0..=1.0`.
    pub fn idle_ratio(&self) -> Option<f64> {
        self.cpu_idle_ratio
            .or_else(|| self.cpu_utilization.map(|busy| 1.0 - busy))
            .filter(|idle| idle.is_finite())
            .map(|idle| idle.clamp(0.0, 1.0))
    }

    /// Free memory as a percent of the total.
    pub fn memory_free_pct(&self) -> Option<u32> {
        let total = self.memory_total_bytes.filter(|total| *total > 0)?;
        let used = self.memory_used_bytes?.min(total);
        Some(((total - used).saturating_mul(100) / total) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_daemon_snapshot_parses_as_a_sample() {
        let wire = json!({
            "sampledAtMs": 10_000_000u64, "platform": "linux", "cpuCount": 8, "cpuUtilization": 0.25,
            "cpuIdleRatio": 0.75, "loadAverage1m": 99.0, "memoryPressure": "Warning",
            "memoryTotalBytes": 100, "memoryUsedBytes": 40, "diskFreeBytes": 5, "sessions": [],
            "unavailable": [], "heldCores": 4.0
        });
        let sample: ResourceSample = serde_json::from_value(wire).unwrap();
        assert_eq!(sample.memory_pressure, Some(MemoryPressure::Warning));
        assert_eq!(sample.held_cores, 4.0);
        assert_eq!(sample.memory_free_pct(), Some(60));
        assert_eq!(sample.idle_ratio(), Some(0.75));
        // A host that could not read its pressure leaves the field out.
        let sample: ResourceSample = serde_json::from_value(
            json!({"sampledAtMs": 1, "cpuCount": 2, "unavailable": ["memory_pressure"]}),
        )
        .unwrap();
        assert_eq!(sample.memory_pressure, None);
    }
}
