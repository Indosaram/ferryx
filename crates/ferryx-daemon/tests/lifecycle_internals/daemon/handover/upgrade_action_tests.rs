#[cfg(unix)]
use super::is_v5_ownership_transfer_enabled;
use super::{idle_upgrade_enabled, successor_lock_wait, upgrade_action, UpgradeAction};

#[test]
fn platform_without_session_transfer_must_refuse_while_sessions_are_live() {
    let decision = upgrade_action(3, false);
    assert_eq!(decision, UpgradeAction::Refuse { live_sessions: 3 });
    assert!(!decision.is_proceed());
    assert_eq!(
        upgrade_action(1, false),
        UpgradeAction::Refuse { live_sessions: 1 }
    );
}

#[test]
fn platform_without_session_transfer_may_proceed_when_no_session_is_live() {
    assert!(upgrade_action(0, false).is_proceed());
}

#[test]
fn unix_session_transfer_keeps_proceeding_with_live_sessions() {
    assert!(upgrade_action(7, true).is_proceed());
    assert!(upgrade_action(0, true).is_proceed());
}

#[test]
fn idle_restart_is_opt_in_only() {
    assert!(idle_upgrade_enabled(Some("1")));
    assert!(idle_upgrade_enabled(Some("true")));
    assert!(idle_upgrade_enabled(Some("TRUE")));
    assert!(!idle_upgrade_enabled(None));
    assert!(!idle_upgrade_enabled(Some("0")));
    assert!(!idle_upgrade_enabled(Some("yes")));
}

#[test]
fn only_declared_successors_wait_for_the_instance_lock() {
    assert_eq!(
        successor_lock_wait(Some("1")),
        Some(std::time::Duration::from_secs(15))
    );
    assert_eq!(
        successor_lock_wait(Some("true")),
        Some(std::time::Duration::from_secs(15))
    );
    assert_eq!(successor_lock_wait(None), None);
    assert_eq!(successor_lock_wait(Some("no")), None);
}

/// Serializes every test that mutates `FERRYX_HANDOVER_V5`; the process environment is
/// global, so parallel mutation would make the gate unobservable.
#[cfg(unix)]
static V5_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Restores the previous flag value on drop, including while unwinding from a panic.
#[cfg(unix)]
struct V5EnvGuard {
    _serialized: std::sync::MutexGuard<'static, ()>,
    previous: Option<std::ffi::OsString>,
}

#[cfg(unix)]
impl V5EnvGuard {
    fn set(value: Option<&str>) -> Self {
        let serialized = V5_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("FERRYX_HANDOVER_V5");
        match value {
            Some(value) => std::env::set_var("FERRYX_HANDOVER_V5", value),
            None => std::env::remove_var("FERRYX_HANDOVER_V5"),
        }
        Self {
            _serialized: serialized,
            previous,
        }
    }
}

#[cfg(unix)]
impl Drop for V5EnvGuard {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(previous) => std::env::set_var("FERRYX_HANDOVER_V5", previous),
            None => std::env::remove_var("FERRYX_HANDOVER_V5"),
        }
    }
}

#[cfg(unix)]
#[test]
fn explicit_zero_or_false_opts_out_to_legacy_routing() {
    {
        let _env = V5EnvGuard::set(None);
        assert!(is_v5_ownership_transfer_enabled());
    }
    for opt_out in ["0", "false", "FALSE", "no", ""] {
        let _env = V5EnvGuard::set(Some(opt_out));
        assert!(
            !is_v5_ownership_transfer_enabled(),
            "{opt_out:?} must opt out of v5 ownership transfer"
        );
    }
    for opt_in in ["1", "true", "TRUE", "True"] {
        let _env = V5EnvGuard::set(Some(opt_in));
        assert!(
            is_v5_ownership_transfer_enabled(),
            "{opt_in:?} must enable v5 ownership transfer"
        );
    }
}
