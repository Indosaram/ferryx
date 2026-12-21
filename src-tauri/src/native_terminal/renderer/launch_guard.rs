//! Crash-loop launch guard for desktop GPU renderer startup.
//!
//! Tracks unclean early exits (processes that crash before [`HEALTHY_MS`]) using
//! a dedicated process-locked `window-launch.lock` file and an atomically replaced
//! `window-launch.json` state record inside the application data directory.
//! After [`RECOVER_AFTER`] consecutive early deaths, the next launch enters
//! recovery mode and asks `gpu_context` to avoid the previously selected hardware
//! adapter.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Number of consecutive early deaths before recovery mode activates.
pub const RECOVER_AFTER: u32 = 2;

/// Minimum uptime (in milliseconds) before a launch is considered healthy and
/// the consecutive early-death counter resets to zero.
pub const HEALTHY_MS: u64 = 30_000;

const LOCK_FILE_NAME: &str = "window-launch.lock";
const STATE_FILE_NAME: &str = "window-launch.json";

/// Adapter selection policy derived from launch-guard state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchAdapterPolicy {
    /// Hardware adapter name from the prior early-failed launch to avoid when
    /// an alternate adapter exists.
    pub avoid_adapter: Option<String>,
    /// True when recovery mode is active (`consecutive_early_deaths >= RECOVER_AFTER`).
    pub force_recovery: bool,
}

/// Persisted state stored atomically in `window-launch.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchGuardState {
    pub consecutive_early_deaths: u32,
    pub previous_gpu: Option<String>,
    pub recovery_mode: bool,
    pub last_launch_ms: u64,
    /// True once this launch stayed alive for at least [`HEALTHY_MS`] or exited cleanly.
    /// Defaults to `false` when deserializing minimal 4-field JSON fixtures.
    #[serde(default)]
    pub healthy: bool,
}

/// Owns the `window-launch.lock` flock and manages atomic updates to `window-launch.json`.
pub struct LaunchGuard {
    _lock: File,
    state_path: PathBuf,
    state: LaunchGuardState,
}

impl LaunchGuard {
    /// Acquires `window-launch.lock` in `dir`, inspects any previous `window-launch.json`,
    /// updates early-death/recovery counters, and atomically persists the new launch record.
    ///
    /// Returns `Ok(None)` when another live process already holds the launch lock.
    pub fn acquire(dir: &Path, now_ms: u64) -> io::Result<Option<Self>> {
        fs::create_dir_all(dir)?;

        // Lock a separate stable file so atomically replacing window-launch.json
        // never releases or orphans the OS advisory lock.
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(LOCK_FILE_NAME))?;

        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(error),
        }

        let state_path = dir.join(STATE_FILE_NAME);
        let prior = load_state_gracefully(&state_path)?;

        let next_state = match prior {
            Some(prev) if !prev.healthy && prev.last_launch_ms > 0 => {
                let consecutive_early_deaths = prev.consecutive_early_deaths.saturating_add(1);
                let recovery_mode = consecutive_early_deaths >= RECOVER_AFTER;
                LaunchGuardState {
                    consecutive_early_deaths,
                    previous_gpu: prev.previous_gpu,
                    recovery_mode,
                    last_launch_ms: now_ms,
                    healthy: false,
                }
            }
            _ => LaunchGuardState {
                consecutive_early_deaths: 0,
                previous_gpu: None,
                recovery_mode: false,
                last_launch_ms: now_ms,
                healthy: false,
            },
        };

        let guard = Self {
            _lock: lock,
            state_path,
            state: next_state,
        };
        guard.persist()?;
        Ok(Some(guard))
    }

    pub fn state(&self) -> &LaunchGuardState {
        &self.state
    }

    pub fn recovery_mode(&self) -> bool {
        self.state.recovery_mode
    }

    pub fn adapter_policy(&self) -> LaunchAdapterPolicy {
        if self.state.recovery_mode {
            LaunchAdapterPolicy {
                avoid_adapter: self.state.previous_gpu.clone(),
                force_recovery: true,
            }
        } else {
            LaunchAdapterPolicy::default()
        }
    }

    /// Records the adapter chosen during startup so a subsequent recovery run
    /// can avoid a hardware GPU driver that died early.
    ///
    /// Software/CPU adapters are intentionally not recorded as `previous_gpu`.
    pub fn record_gpu(&mut self, adapter_name: &str, is_cpu: bool) -> io::Result<()> {
        if self.state.healthy || is_cpu || adapter_name.trim().is_empty() {
            return Ok(());
        }
        if self.state.previous_gpu.as_deref() == Some(adapter_name) {
            return Ok(());
        }
        self.state.previous_gpu = Some(adapter_name.to_owned());
        self.persist()
    }

    /// Marks the launch healthy if at least [`HEALTHY_MS`] have elapsed since startup.
    pub fn mark_healthy_if_elapsed(&mut self, now_ms: u64) -> io::Result<bool> {
        if self.state.healthy {
            return Ok(false);
        }
        if now_ms.saturating_sub(self.state.last_launch_ms) < HEALTHY_MS {
            return Ok(false);
        }
        self.mark_healthy()?;
        Ok(true)
    }

    /// Marks the current launch healthy and resets the early-death counter and recovery mode.
    pub fn mark_healthy(&mut self) -> io::Result<()> {
        if self.state.healthy
            && self.state.consecutive_early_deaths == 0
            && !self.state.recovery_mode
            && self.state.previous_gpu.is_none()
        {
            return Ok(());
        }
        self.state.consecutive_early_deaths = 0;
        self.state.previous_gpu = None;
        self.state.recovery_mode = false;
        self.state.healthy = true;
        self.persist()
    }

    fn persist(&self) -> io::Result<()> {
        write_json_atomic(&self.state_path, &self.state)
    }
}

fn load_state_gracefully(path: &Path) -> io::Result<Option<LaunchGuardState>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    match serde_json::from_slice::<LaunchGuardState>(&bytes) {
        Ok(state) => Ok(Some(state)),
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "corrupt window-launch.json; resetting launch guard state"
            );
            Ok(None)
        }
    }
}

fn write_json_atomic(path: &Path, state: &LaunchGuardState) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut tmp, state)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

static GLOBAL_GUARD: OnceLock<Mutex<Option<LaunchGuard>>> = OnceLock::new();

fn global_slot() -> &'static Mutex<Option<LaunchGuard>> {
    GLOBAL_GUARD.get_or_init(|| Mutex::new(None))
}

/// Starts the process-global launch guard in the given `app_data_dir`.
///
/// Safe to call once during desktop startup; subsequent calls are no-ops once active.
pub fn start_in_dir(app_data_dir: &Path) -> io::Result<bool> {
    let mut slot = global_slot().lock();
    if slot.is_some() {
        return Ok(false);
    }
    match LaunchGuard::acquire(app_data_dir, now_unix_ms())? {
        Some(guard) => {
            if guard.recovery_mode() {
                tracing::warn!(
                    early_deaths = guard.state().consecutive_early_deaths,
                    previous_gpu = ?guard.state().previous_gpu,
                    "GPU launch guard entered recovery mode"
                );
            }
            *slot = Some(guard);
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Returns the active process-global adapter selection policy, or default when inactive.
pub fn adapter_policy() -> LaunchAdapterPolicy {
    global_slot()
        .lock()
        .as_ref()
        .map(LaunchGuard::adapter_policy)
        .unwrap_or_default()
}

/// Records the selected adapter name against the process-global launch guard, if active.
pub fn record_selected_adapter(adapter_name: &str, is_cpu: bool) {
    if let Some(guard) = global_slot().lock().as_mut() {
        if let Err(error) = guard.record_gpu(adapter_name, is_cpu) {
            tracing::warn!(%error, "failed to record selected GPU adapter in launch guard");
        }
    }
}

/// Marks the process-global launch guard healthy if at least [`HEALTHY_MS`] have elapsed.
pub fn mark_healthy_if_elapsed() {
    if let Some(guard) = global_slot().lock().as_mut() {
        if let Err(error) = guard.mark_healthy_if_elapsed(now_unix_ms()) {
            tracing::warn!(%error, "failed to mark launch guard healthy");
        }
    }
}

/// Unconditionally marks the process-global launch guard healthy (e.g. clean shutdown).
pub fn mark_healthy() {
    if let Some(guard) = global_slot().lock().as_mut() {
        if let Err(error) = guard.mark_healthy() {
            tracing::warn!(%error, "failed to mark launch guard healthy");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn enters_recovery_after_two_early_deaths_and_resets_after_healthy_ms() {
        let dir = tempdir().unwrap();

        // Launch 1: fresh start, records hardware GPU, crashes early (dropped without mark_healthy).
        {
            let mut g1 = LaunchGuard::acquire(dir.path(), 1_000).unwrap().unwrap();
            assert_eq!(g1.state().consecutive_early_deaths, 0);
            assert!(!g1.recovery_mode());
            assert_eq!(g1.adapter_policy(), LaunchAdapterPolicy::default());
            g1.record_gpu("VendorX GPU", false).unwrap();
            assert_eq!(g1.state().previous_gpu.as_deref(), Some("VendorX GPU"));
        }

        // Launch 2: 1st early death recorded, still below RECOVER_AFTER (2).
        {
            let mut g2 = LaunchGuard::acquire(dir.path(), 5_000).unwrap().unwrap();
            assert_eq!(g2.state().consecutive_early_deaths, 1);
            assert!(!g2.recovery_mode());
            assert_eq!(g2.state().previous_gpu.as_deref(), Some("VendorX GPU"));
            // Elapsed < HEALTHY_MS must NOT reset state.
            assert!(!g2
                .mark_healthy_if_elapsed(5_000 + HEALTHY_MS - 1)
                .unwrap());
            assert_eq!(g2.state().consecutive_early_deaths, 1);
        }

        // Launch 3: 2nd early death recorded -> recovery mode activates with avoid_adapter.
        {
            let mut g3 = LaunchGuard::acquire(dir.path(), 10_000).unwrap().unwrap();
            assert_eq!(g3.state().consecutive_early_deaths, 2);
            assert!(g3.recovery_mode());
            assert_eq!(
                g3.adapter_policy(),
                LaunchAdapterPolicy {
                    avoid_adapter: Some("VendorX GPU".into()),
                    force_recovery: true,
                }
            );
            // Software adapter must not overwrite previous_gpu.
            g3.record_gpu("llvmpipe", true).unwrap();
            assert_eq!(g3.state().previous_gpu.as_deref(), Some("VendorX GPU"));

            // Healthy tick at >= HEALTHY_MS resets counter and exits recovery mode.
            assert!(g3
                .mark_healthy_if_elapsed(10_000 + HEALTHY_MS)
                .unwrap());
            assert_eq!(g3.state().consecutive_early_deaths, 0);
            assert!(!g3.recovery_mode());
            assert!(g3.state().previous_gpu.is_none());
            assert!(g3.state().healthy);
        }

        // Launch 4: after healthy reset, starts completely clean.
        {
            let g4 = LaunchGuard::acquire(dir.path(), 50_000).unwrap().unwrap();
            assert_eq!(g4.state().consecutive_early_deaths, 0);
            assert!(!g4.recovery_mode());
            assert!(g4.state().previous_gpu.is_none());
        }
    }

    #[test]
    fn corrupt_window_launch_json_resets_gracefully() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join(STATE_FILE_NAME);
        fs::write(&state_path, b"{not valid json!!!").unwrap();

        let guard = LaunchGuard::acquire(dir.path(), 42_000).unwrap().unwrap();
        assert_eq!(guard.state().consecutive_early_deaths, 0);
        assert!(!guard.recovery_mode());
        assert!(guard.state().previous_gpu.is_none());
        assert_eq!(guard.state().last_launch_ms, 42_000);

        // Persisted file is now valid JSON.
        let reloaded: LaunchGuardState =
            serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
        assert_eq!(&reloaded, guard.state());
    }

    #[test]
    fn second_concurrent_acquire_returns_none_while_lock_is_held() {
        let dir = tempdir().unwrap();
        let _first = LaunchGuard::acquire(dir.path(), 1_000).unwrap().unwrap();
        let second = LaunchGuard::acquire(dir.path(), 2_000).unwrap();
        assert!(second.is_none());
    }
}
