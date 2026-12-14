//! Linux tray over StatusNotifierItem/AppIndicator.
//!
//! `tray-icon` creates the indicator through `libappindicator`, which dlopens
//! `libayatana-appindicator3`/`libappindicator3` on first use and panics when neither loads.
//! Even with the library present, a session without a StatusNotifier host (stock GNOME
//! without the AppIndicator extension) shows nothing. Both are probed before the tray is
//! built, and either gap reports `LINUX_INDICATOR_UNAVAILABLE`; the in-app header badge
//! stays the visible count.

#[cfg(target_os = "linux")]
use tauri::tray::TrayIcon;
#[cfg(target_os = "linux")]
use tauri::Runtime;

use super::REASON_LINUX_INDICATOR_UNAVAILABLE;

/// Library names in the order `libappindicator-sys` tries them.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const INDICATOR_LIBRARIES: [&str; 4] = [
    "libayatana-appindicator3.so.1",
    "libappindicator3.so.1",
    "libayatana-appindicator3.so",
    "libappindicator3.so",
];

/// Well-known bus name of the StatusNotifier host registry.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const STATUS_NOTIFIER_WATCHER: &str = "org.kde.StatusNotifierWatcher";

/// Outcome of asking the session bus whether a StatusNotifier host is registered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WatcherProbe {
    Present,
    Absent,
    /// No session bus, or the bus call failed.
    Unreachable(String),
}

/// Decides tray availability from the two probe results; pure so it is testable anywhere.
pub(super) fn classify_indicator_probe(
    library_loadable: bool,
    watcher: &WatcherProbe,
) -> Result<(), &'static str> {
    if !library_loadable {
        return Err(REASON_LINUX_INDICATOR_UNAVAILABLE);
    }
    match watcher {
        WatcherProbe::Present => Ok(()),
        WatcherProbe::Absent | WatcherProbe::Unreachable(_) => {
            Err(REASON_LINUX_INDICATOR_UNAVAILABLE)
        }
    }
}

/// Blocking: dlopens the indicator library and queries the session bus. Must not run on a
/// Tokio worker (zbus's blocking API starts its own runtime there).
#[cfg(target_os = "linux")]
pub(super) fn probe_indicator_host() -> Result<(), &'static str> {
    let library_loadable = indicator_library_loadable();
    let watcher = if library_loadable {
        probe_status_notifier_watcher()
    } else {
        WatcherProbe::Absent
    };
    let verdict = classify_indicator_probe(library_loadable, &watcher);
    if verdict.is_err() {
        let bus_error = match &watcher {
            WatcherProbe::Unreachable(error) => error.as_str(),
            WatcherProbe::Present | WatcherProbe::Absent => "",
        };
        tracing::info!(
            library_loadable,
            bus_error,
            "tray unavailable: no AppIndicator library or StatusNotifier host"
        );
    }
    verdict
}

#[cfg(target_os = "linux")]
fn indicator_library_loadable() -> bool {
    INDICATOR_LIBRARIES.iter().any(|name| {
        let Ok(name) = std::ffi::CString::new(*name) else {
            return false;
        };
        // SAFETY: `name` is a valid NUL-terminated string; a non-null handle is closed at once.
        unsafe {
            let handle = libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if handle.is_null() {
                false
            } else {
                libc::dlclose(handle);
                true
            }
        }
    })
}

#[cfg(target_os = "linux")]
fn probe_status_notifier_watcher() -> WatcherProbe {
    let connection = match zbus::blocking::Connection::session() {
        Ok(connection) => connection,
        Err(error) => return WatcherProbe::Unreachable(error.to_string()),
    };
    let proxy = match zbus::blocking::Proxy::new(
        &connection,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    ) {
        Ok(proxy) => proxy,
        Err(error) => return WatcherProbe::Unreachable(error.to_string()),
    };
    let reply: zbus::Result<bool> = proxy.call("NameHasOwner", &(STATUS_NOTIFIER_WATCHER,));
    match reply {
        Ok(true) => WatcherProbe::Present,
        Ok(false) => WatcherProbe::Absent,
        Err(error) => WatcherProbe::Unreachable(error.to_string()),
    }
}

/// The indicator label carries the count; AppIndicator has no tooltip.
#[cfg(target_os = "linux")]
pub(super) fn apply_count<R: Runtime>(tray: &TrayIcon<R>, count: u32) -> tauri::Result<()> {
    tray.set_title(crate::notification::format_badge_label(count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_indicator_library_is_unavailable() {
        assert_eq!(
            classify_indicator_probe(false, &WatcherProbe::Present),
            Err(REASON_LINUX_INDICATOR_UNAVAILABLE)
        );
    }

    #[test]
    fn session_without_status_notifier_host_is_unavailable() {
        assert_eq!(
            classify_indicator_probe(true, &WatcherProbe::Absent),
            Err(REASON_LINUX_INDICATOR_UNAVAILABLE)
        );
        let bus_down = WatcherProbe::Unreachable("no session bus".into());
        assert_eq!(
            classify_indicator_probe(true, &bus_down),
            Err(REASON_LINUX_INDICATOR_UNAVAILABLE)
        );
        let WatcherProbe::Unreachable(reason) = &bus_down else {
            unreachable!("constructed as Unreachable");
        };
        assert_eq!(reason, "no session bus");
    }

    #[test]
    fn library_and_host_present_is_available() {
        assert_eq!(
            classify_indicator_probe(true, &WatcherProbe::Present),
            Ok(())
        );
    }

    #[test]
    fn probe_names_match_libappindicator_sys_load_order() {
        assert_eq!(INDICATOR_LIBRARIES[0], "libayatana-appindicator3.so.1");
        assert!(INDICATOR_LIBRARIES
            .iter()
            .all(|name| name.starts_with("lib")));
        assert_eq!(STATUS_NOTIFIER_WATCHER, "org.kde.StatusNotifierWatcher");
    }
}
