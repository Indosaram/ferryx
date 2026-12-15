//! Keeps the host out of system sleep while Ferryx works for a remote client.
//!
//! [`SystemAwakeGuard`] is refcounted process-wide: the first live guard takes one OS
//! assertion and the last one to drop releases it. The assertion blocks system sleep, not
//! display sleep: macOS `PreventUserIdleSystemSleep`, a Windows `PowerRequestSystemRequired`
//! power request, and a logind `sleep` block inhibitor on Linux (falling back to the session's
//! `org.freedesktop.ScreenSaver` idle inhibitor when logind refuses). A failed acquisition is
//! logged once and the guard still counts, so callers never branch on platform support; why it
//! failed is kept as an [`InhibitRefusal`] for status reports.
//!
//! On Linux, logind asks polkit (`org.freedesktop.login1.inhibit-block-sleep`) before it hands a
//! block inhibitor to a process outside an active seat session, such as a headless
//! `ferryx --daemon` under `systemd --user`. The .deb/.rpm packages and the build-host
//! provisioner install `packaging/linux/50-ferryx-sleep-inhibit.rules`, which grants that action
//! to members of the `ferryx` group; without it the request is refused with
//! [`InhibitRefusal::AuthorizationRequired`].
//!
//! Acquiring, dropping and [`on_battery_below`] can block on an OS round trip (D-Bus, sysfs);
//! call them from a blocking context such as `crate::ipc::run_blocking`.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
use unsupported as platform;
#[cfg(target_os = "windows")]
use win32 as platform;

/// Leads every OS-visible assertion so `pmset -g assertions`, `systemd-inhibit --list` and
/// `powercfg /requests` attribute it to Ferryx.
const APP_NAME: &str = "Ferryx";

static HOLDERS: Mutex<Holders<platform::Native>> = Mutex::new(Holders::new());
static WARNED: AtomicBool = AtomicBool::new(false);

/// Why the OS did not take Ferryx's sleep assertion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InhibitRefusal {
    /// The OS needs an authorization Ferryx does not hold: on Linux, logind's polkit check for
    /// a process outside an active session (install Ferryx's polkit rule and join the
    /// `ferryx` group).
    AuthorizationRequired,
    /// This platform has no sleep inhibitor Ferryx can use.
    Unsupported,
    /// The inhibitor service failed or is not reachable.
    Unavailable,
}

impl InhibitRefusal {
    /// Classifies a failed acquisition. Platform code reports a missing authorization as
    /// `PermissionDenied` and a platform without an inhibitor as `Unsupported`.
    fn of(error: &io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::PermissionDenied => Self::AuthorizationRequired,
            io::ErrorKind::Unsupported => Self::Unsupported,
            _ => Self::Unavailable,
        }
    }
}

/// D-Bus errors logind answers `Inhibit` with when polkit did not authorize the caller.
#[cfg(any(target_os = "linux", test))]
fn is_authorization_error(name: &str) -> bool {
    matches!(
        name,
        "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired"
            | "org.freedesktop.DBus.Error.AccessDenied"
    )
}

/// Holds the host awake until dropped.
#[must_use = "the host may sleep again as soon as the guard is dropped"]
pub struct SystemAwakeGuard(());

impl SystemAwakeGuard {
    /// Registers one holder. Only the first concurrent holder's `reason` reaches the OS.
    pub fn acquire(reason: &str) -> Self {
        let result = holders().enter(|| platform::Native::acquire(reason));
        match result {
            Ok(()) => tracing::debug!(reason, "system awake guard acquired"),
            Err(error) => {
                if !WARNED.swap(true, Ordering::Relaxed) {
                    tracing::warn!(%error, "system sleep inhibition unavailable");
                }
            }
        }
        Self(())
    }

    /// Whether an OS assertion currently backs the live guards. False after a failed first
    /// acquisition, which is retried only once every guard has dropped. Blocks like `acquire`.
    pub fn is_effective(&self) -> bool {
        holders().native.is_some()
    }

    /// Why no OS assertion backs the live guards, or `None` when one does. Blocks like
    /// `acquire`.
    pub fn refusal(&self) -> Option<InhibitRefusal> {
        holders().refused
    }
}

impl Drop for SystemAwakeGuard {
    fn drop(&mut self) {
        // The last holder releases while the lock is held, so a concurrent acquire never
        // overlaps a second OS assertion with the one being released.
        let mut state = holders();
        drop(state.leave());
        tracing::debug!(holders = state.count, "system awake guard released");
    }
}

fn holders() -> MutexGuard<'static, Holders<platform::Native>> {
    HOLDERS.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Holders<N> {
    count: usize,
    native: Option<N>,
    refused: Option<InhibitRefusal>,
}

impl<N> Holders<N> {
    const fn new() -> Self {
        Self {
            count: 0,
            native: None,
            refused: None,
        }
    }

    fn enter(&mut self, acquire: impl FnOnce() -> io::Result<N>) -> io::Result<()> {
        self.count += 1;
        if self.count == 1 {
            match acquire() {
                Ok(native) => self.native = Some(native),
                Err(error) => {
                    self.refused = Some(InhibitRefusal::of(&error));
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    fn leave(&mut self) -> Option<N> {
        self.count -= 1;
        if self.count == 0 {
            self.refused = None;
            self.native.take()
        } else {
            None
        }
    }
}

/// True only when the host runs on battery with less than `percent` charge left. A machine
/// without a system battery, or on external power, returns false.
pub fn on_battery_below(percent: u8) -> bool {
    platform::battery().is_some_and(|battery| battery.discharging && battery.percent < percent)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Battery {
    discharging: bool,
    percent: u8,
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn combine(cells: impl IntoIterator<Item = Battery>) -> Option<Battery> {
    let (mut count, mut total, mut discharging) = (0u32, 0u32, false);
    for cell in cells {
        count += 1;
        total += u32::from(cell.percent);
        discharging |= cell.discharging;
    }
    let percent = u8::try_from(total.checked_div(count)?).ok()?;
    Some(Battery {
        discharging,
        percent,
    })
}

#[cfg(any(target_os = "macos", test))]
fn iops_source(state: &str, current: i64, max: i64) -> Option<Battery> {
    if max <= 0 || current < 0 {
        return None;
    }
    let percent = u8::try_from((current.min(max) * 100) / max).ok()?;
    Some(Battery {
        discharging: state == "Battery Power",
        percent,
    })
}

#[cfg(any(target_os = "windows", test))]
fn from_system_power_status(ac_line: u8, flags: u8, percent: u8) -> Option<Battery> {
    const NO_SYSTEM_BATTERY: u8 = 128;
    const UNKNOWN: u8 = 255;
    if flags == UNKNOWN || flags & NO_SYSTEM_BATTERY != 0 || percent > 100 {
        return None;
    }
    Some(Battery {
        discharging: ac_line == 0,
        percent,
    })
}

#[cfg(any(target_os = "linux", test))]
fn read_power_supply(root: &std::path::Path) -> Option<Battery> {
    let mut mains_online = false;
    let mut cells = Vec::new();
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let supply = entry.path();
        let read = |name: &str| {
            std::fs::read_to_string(supply.join(name))
                .ok()
                .map(|value| value.trim().to_owned())
        };
        match read("type").as_deref() {
            Some("Mains" | "USB") => mains_online |= read("online").as_deref() == Some("1"),
            // `scope=Device` marks a peripheral's battery (mouse, headset), not the host's.
            Some("Battery") if read("scope").as_deref() != Some("Device") => {
                if let Some(percent) = read("capacity").and_then(|value| value.parse::<u8>().ok()) {
                    cells.push(Battery {
                        discharging: read("status").as_deref() == Some("Discharging"),
                        percent: percent.min(100),
                    });
                }
            }
            _ => {}
        }
    }
    combine(cells).map(|battery| Battery {
        discharging: battery.discharging && !mains_online,
        ..battery
    })
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{Battery, APP_NAME};
    use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType};
    use std::{ffi::c_void, io, ptr::NonNull};

    const PREVENT_USER_IDLE_SYSTEM_SLEEP: &str = "PreventUserIdleSystemSleep";
    const ASSERTION_LEVEL_ON: u32 = 255;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            kind: &CFString,
            level: u32,
            name: &CFString,
            id: *mut u32,
        ) -> i32;
        fn IOPMAssertionRelease(id: u32) -> i32;
        fn IOPSCopyPowerSourcesInfo() -> Option<NonNull<CFType>>;
        fn IOPSCopyPowerSourcesList(blob: &CFType) -> Option<NonNull<CFArray>>;
        fn IOPSGetPowerSourceDescription(
            blob: &CFType,
            source: *const c_void,
        ) -> *const CFDictionary;
    }

    pub(super) struct Native(u32);

    impl Native {
        pub(super) fn acquire(reason: &str) -> io::Result<Self> {
            let kind = CFString::from_static_str(PREVENT_USER_IDLE_SYSTEM_SLEEP);
            let name = CFString::from_str(&format!("{APP_NAME}: {reason}"));
            let mut id = 0;
            // SAFETY: both CF strings and the output slot stay live for the call; a successful
            // assertion id is released exactly once, by Native::drop.
            let status =
                unsafe { IOPMAssertionCreateWithName(&kind, ASSERTION_LEVEL_ON, &name, &mut id) };
            if status != 0 {
                return Err(io::Error::other(format!(
                    "IOPMAssertionCreateWithName: {status:#x}"
                )));
            }
            Ok(Self(id))
        }
    }

    impl Drop for Native {
        fn drop(&mut self) {
            // SAFETY: self owns the assertion id returned by IOPMAssertionCreateWithName.
            let status = unsafe { IOPMAssertionRelease(self.0) };
            if status != 0 {
                tracing::warn!(status, "IOPMAssertionRelease failed");
            }
        }
    }

    pub(super) fn battery() -> Option<Battery> {
        // SAFETY: a Copy function returns a +1 reference (or null), which CFRetained adopts.
        let info = unsafe { CFRetained::from_raw(IOPSCopyPowerSourcesInfo()?) };
        // SAFETY: as above; `info` is the live blob IOPSCopyPowerSourcesList reads.
        let list = unsafe { CFRetained::from_raw(IOPSCopyPowerSourcesList(&info)?) };
        let state_key = CFString::from_static_str("Power Source State");
        let current_key = CFString::from_static_str("Current Capacity");
        let max_key = CFString::from_static_str("Max Capacity");
        let cells = (0..list.count()).filter_map(|index| {
            // SAFETY: index is within the list, whose elements are the power-source handles
            // IOPSGetPowerSourceDescription expects; the description is borrowed from `info`,
            // which outlives this closure.
            let description = unsafe {
                IOPSGetPowerSourceDescription(&info, list.value_at_index(index)).as_ref()
            }?;
            let state = value(description, &state_key)?
                .downcast_ref::<CFString>()?
                .to_string();
            let current = value(description, &current_key)?
                .downcast_ref::<CFNumber>()?
                .as_i64()?;
            let max = value(description, &max_key)?
                .downcast_ref::<CFNumber>()?
                .as_i64()?;
            super::iops_source(&state, current, max)
        });
        super::combine(cells)
    }

    fn value<'a>(dictionary: &'a CFDictionary, key: &CFString) -> Option<&'a CFType> {
        let key: *const CFString = key;
        // SAFETY: the key is a live CFString; a returned value is owned by the dictionary and
        // borrowed for the dictionary's lifetime.
        unsafe { dictionary.value(key.cast()).cast::<CFType>().as_ref() }
    }
}

#[cfg(target_os = "windows")]
mod win32 {
    use super::{Battery, APP_NAME};
    use std::io;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Power::{
        GetSystemPowerStatus, PowerClearRequest, PowerCreateRequest, PowerRequestSystemRequired,
        PowerSetRequest, SYSTEM_POWER_STATUS,
    };
    use windows_sys::Win32::System::SystemServices::POWER_REQUEST_CONTEXT_VERSION;
    use windows_sys::Win32::System::Threading::{
        POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
    };

    struct Request(HANDLE);

    impl Drop for Request {
        fn drop(&mut self) {
            // SAFETY: self owns the handle returned by PowerCreateRequest.
            if unsafe { CloseHandle(self.0) } == 0 {
                tracing::warn!(error = %io::Error::last_os_error(), "power request close failed");
            }
        }
    }

    pub(super) struct Native(Request);

    // SAFETY: a power request is a kernel handle; PowerClearRequest and CloseHandle accept it
    // from any thread.
    unsafe impl Send for Native {}

    impl Native {
        pub(super) fn acquire(reason: &str) -> io::Result<Self> {
            let mut text: Vec<u16> = format!("{APP_NAME}: {reason}")
                .encode_utf16()
                .chain(Some(0))
                .collect();
            let context = REASON_CONTEXT {
                Version: POWER_REQUEST_CONTEXT_VERSION,
                Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
                Reason: REASON_CONTEXT_0 {
                    SimpleReasonString: text.as_mut_ptr(),
                },
            };
            // SAFETY: the context and its NUL-terminated reason outlive the call, which copies
            // the reason into the request.
            let handle = unsafe { PowerCreateRequest(&context) };
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let request = Request(handle);
            // SAFETY: request holds a valid power request handle.
            if unsafe { PowerSetRequest(request.0, PowerRequestSystemRequired) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(request))
        }
    }

    impl Drop for Native {
        fn drop(&mut self) {
            // SAFETY: the request was set by acquire and its handle is still open.
            if unsafe { PowerClearRequest(self.0 .0, PowerRequestSystemRequired) } == 0 {
                tracing::warn!(error = %io::Error::last_os_error(), "power request clear failed");
            }
        }
    }

    pub(super) fn battery() -> Option<Battery> {
        // SAFETY: SYSTEM_POWER_STATUS is plain old data; all-zero is a valid value.
        let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
        // SAFETY: status is a valid, writable SYSTEM_POWER_STATUS.
        if unsafe { GetSystemPowerStatus(&mut status) } == 0 {
            return None;
        }
        super::from_system_power_status(
            status.ACLineStatus,
            status.BatteryFlag,
            status.BatteryLifePercent,
        )
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Battery, APP_NAME};
    use std::{io, os::fd::OwnedFd, path::Path, sync::mpsc, thread};
    use zbus::blocking::{Connection, Proxy};

    const SCREEN_SAVER: &str = "org.freedesktop.ScreenSaver";
    const SCREEN_SAVER_PATH: &str = "/org/freedesktop/ScreenSaver";

    pub(super) struct Native {
        release: Option<mpsc::Sender<()>>,
        holder: Option<thread::JoinHandle<()>>,
    }

    impl Native {
        pub(super) fn acquire(reason: &str) -> io::Result<Self> {
            let reason = reason.to_owned();
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            let (release, release_rx) = mpsc::channel::<()>();
            // zbus's blocking API drives its own executor (a Tokio runtime once its `tokio`
            // feature is on), which panics inside a runtime. A plain thread owns every bus call.
            let holder = thread::Builder::new()
                .name("ferryx-sleep-inhibit".into())
                .spawn(move || match Held::acquire(&reason) {
                    Ok(held) => {
                        if ready_tx.send(Ok(held.mechanism())).is_ok() {
                            // Native::drop disconnects the sender; that is the release signal.
                            let _released = release_rx.recv();
                        }
                        drop(held);
                    }
                    Err(error) => {
                        let _unheard = ready_tx.send(Err(error));
                    }
                })?;
            match ready_rx.recv() {
                Ok(Ok(mechanism)) => {
                    tracing::debug!(mechanism, "system sleep inhibited");
                    Ok(Self {
                        release: Some(release),
                        holder: Some(holder),
                    })
                }
                Ok(Err(error)) => {
                    join(holder);
                    Err(error)
                }
                Err(_) => {
                    join(holder);
                    Err(io::Error::other("sleep inhibitor thread exited"))
                }
            }
        }
    }

    impl Drop for Native {
        fn drop(&mut self) {
            drop(self.release.take());
            if let Some(holder) = self.holder.take() {
                join(holder);
            }
        }
    }

    fn join(holder: thread::JoinHandle<()>) {
        if holder.join().is_err() {
            tracing::warn!("sleep inhibitor thread panicked");
        }
    }

    enum Held {
        /// logind keeps the inhibitor exactly as long as this descriptor stays open.
        Logind { _inhibitor: OwnedFd },
        /// The cookie belongs to this connection's bus name; disconnecting also releases it.
        ScreenSaver { connection: Connection, cookie: u32 },
    }

    impl Held {
        fn acquire(reason: &str) -> io::Result<Self> {
            let logind_error = match logind_inhibit(reason) {
                Ok(fd) => return Ok(Self::Logind { _inhibitor: fd }),
                Err(error) => error,
            };
            match screen_saver_inhibit(reason) {
                Ok((connection, cookie)) => {
                    tracing::debug!(%logind_error, "logind refused the sleep inhibitor; using ScreenSaver");
                    Ok(Self::ScreenSaver { connection, cookie })
                }
                Err(screen_saver_error) => {
                    // A headless daemon has no session bus to fall back on, so logind's polkit
                    // answer decides what the refusal is.
                    let kind = match &logind_error {
                        zbus::Error::MethodError(name, _, _)
                            if super::is_authorization_error(name.as_str()) =>
                        {
                            io::ErrorKind::PermissionDenied
                        }
                        _ => io::ErrorKind::Other,
                    };
                    Err(io::Error::new(
                        kind,
                        format!("logind: {logind_error}; ScreenSaver: {screen_saver_error}"),
                    ))
                }
            }
        }

        fn mechanism(&self) -> &'static str {
            match self {
                Self::Logind { .. } => "logind",
                Self::ScreenSaver { .. } => "ScreenSaver",
            }
        }
    }

    impl Drop for Held {
        fn drop(&mut self) {
            if let Self::ScreenSaver { connection, cookie } = self {
                if let Err(error) = screen_saver_uninhibit(connection, *cookie) {
                    tracing::debug!(%error, "ScreenSaver UnInhibit failed; disconnecting releases it");
                }
            }
        }
    }

    fn logind_inhibit(reason: &str) -> zbus::Result<OwnedFd> {
        let connection = Connection::system()?;
        let manager = Proxy::new(
            &connection,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )?;
        let fd: zbus::zvariant::OwnedFd =
            manager.call("Inhibit", &("sleep", APP_NAME, reason, "block"))?;
        Ok(fd.into())
    }

    fn screen_saver_inhibit(reason: &str) -> zbus::Result<(Connection, u32)> {
        let connection = Connection::session()?;
        let cookie = Proxy::new(&connection, SCREEN_SAVER, SCREEN_SAVER_PATH, SCREEN_SAVER)?
            .call("Inhibit", &(APP_NAME, reason))?;
        Ok((connection, cookie))
    }

    fn screen_saver_uninhibit(connection: &Connection, cookie: u32) -> zbus::Result<()> {
        Proxy::new(connection, SCREEN_SAVER, SCREEN_SAVER_PATH, SCREEN_SAVER)?
            .call("UnInhibit", &(cookie,))
    }

    pub(super) fn battery() -> Option<Battery> {
        super::read_power_supply(Path::new("/sys/class/power_supply"))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod unsupported {
    use super::Battery;
    use std::io;

    pub(super) struct Native;

    impl Native {
        pub(super) fn acquire(_reason: &str) -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no system sleep inhibitor on this platform",
            ))
        }
    }

    pub(super) fn battery() -> Option<Battery> {
        None
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    struct Assertion(Arc<AtomicUsize>);

    impl Drop for Assertion {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn first_holder_acquires_and_last_holder_releases() {
        let released = Arc::new(AtomicUsize::new(0));
        let mut acquired = 0;
        let mut holders = Holders::new();
        for _ in 0..3 {
            holders
                .enter(|| {
                    acquired += 1;
                    Ok(Assertion(Arc::clone(&released)))
                })
                .unwrap();
        }
        assert_eq!(acquired, 1);
        drop(holders.leave());
        drop(holders.leave());
        assert_eq!(released.load(Ordering::SeqCst), 0);
        drop(holders.leave());
        assert_eq!(released.load(Ordering::SeqCst), 1);
        assert_eq!(holders.count, 0);
    }

    #[test]
    fn a_refused_acquire_is_kept_until_the_last_holder_leaves() {
        let mut holders = Holders::<()>::new();
        let denied = io::Error::new(io::ErrorKind::PermissionDenied, "polkit");
        assert!(holders.enter(|| Err(denied)).is_err());
        assert_eq!(
            holders.refused,
            Some(InhibitRefusal::AuthorizationRequired)
        );
        holders.enter(|| panic!("not retried while held")).unwrap();
        assert!(holders.leave().is_none());
        assert_eq!(
            holders.refused,
            Some(InhibitRefusal::AuthorizationRequired)
        );
        assert!(holders.leave().is_none());
        assert_eq!(holders.refused, None);
        holders.enter(|| Ok(())).unwrap();
        assert_eq!(holders.refused, None);
    }

    #[test]
    fn refusals_are_classified_by_error_kind_and_logind_error_name() {
        let refusal = |kind| InhibitRefusal::of(&io::Error::new(kind, "x"));
        assert_eq!(
            refusal(io::ErrorKind::PermissionDenied),
            InhibitRefusal::AuthorizationRequired
        );
        assert_eq!(
            refusal(io::ErrorKind::Unsupported),
            InhibitRefusal::Unsupported
        );
        assert_eq!(refusal(io::ErrorKind::Other), InhibitRefusal::Unavailable);
        assert!(is_authorization_error(
            "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired"
        ));
        assert!(is_authorization_error("org.freedesktop.DBus.Error.AccessDenied"));
        assert!(!is_authorization_error("org.freedesktop.DBus.Error.ServiceUnknown"));
        assert_eq!(
            serde_json::to_value(InhibitRefusal::AuthorizationRequired).unwrap(),
            "authorizationRequired"
        );
    }

    #[test]
    fn failed_acquire_still_counts_and_the_next_first_holder_retries() {
        let released = Arc::new(AtomicUsize::new(0));
        let mut holders = Holders::new();
        assert!(holders
            .enter(|| Err::<Assertion, _>(io::Error::other("denied")))
            .is_err());
        holders
            .enter(|| panic!("a second concurrent holder must not retry"))
            .unwrap();
        assert!(holders.leave().is_none());
        assert!(holders.leave().is_none());
        holders
            .enter(|| Ok(Assertion(Arc::clone(&released))))
            .unwrap();
        assert!(holders.native.is_some());
        drop(holders.leave());
        assert_eq!(released.load(Ordering::SeqCst), 1);
    }

    fn supply(root: &std::path::Path, name: &str, files: &[(&str, &str)]) {
        let dir = root.join(name);
        std::fs::create_dir(&dir).unwrap();
        for (file, value) in files {
            std::fs::write(dir.join(file), format!("{value}\n")).unwrap();
        }
    }

    #[test]
    fn sysfs_laptop_on_battery_reports_its_charge() {
        let root = tempfile::tempdir().unwrap();
        supply(root.path(), "AC", &[("type", "Mains"), ("online", "0")]);
        supply(
            root.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("status", "Discharging"),
                ("capacity", "15"),
            ],
        );
        supply(
            root.path(),
            "hidpp_battery_0",
            &[
                ("type", "Battery"),
                ("scope", "Device"),
                ("status", "Discharging"),
                ("capacity", "90"),
            ],
        );
        let battery = read_power_supply(root.path());
        assert_eq!(
            battery,
            Some(Battery {
                discharging: true,
                percent: 15
            })
        );
    }

    #[test]
    fn sysfs_charger_online_overrides_a_discharging_status() {
        let root = tempfile::tempdir().unwrap();
        supply(
            root.path(),
            "ucsi-source-psy-1",
            &[("type", "USB"), ("online", "1")],
        );
        supply(
            root.path(),
            "BAT0",
            &[
                ("type", "Battery"),
                ("status", "Discharging"),
                ("capacity", "10"),
            ],
        );
        supply(
            root.path(),
            "BAT1",
            &[
                ("type", "Battery"),
                ("status", "Unknown"),
                ("capacity", "30"),
            ],
        );
        assert_eq!(
            read_power_supply(root.path()),
            Some(Battery {
                discharging: false,
                percent: 20
            })
        );
    }

    #[test]
    fn sysfs_desktop_without_battery_has_no_reading() {
        let root = tempfile::tempdir().unwrap();
        supply(root.path(), "AC", &[("type", "Mains"), ("online", "1")]);
        assert_eq!(read_power_supply(root.path()), None);
        assert_eq!(read_power_supply(&root.path().join("missing")), None);
    }

    #[test]
    fn windows_power_status_maps_flags() {
        assert_eq!(
            from_system_power_status(0, 2, 12),
            Some(Battery {
                discharging: true,
                percent: 12
            })
        );
        assert_eq!(
            from_system_power_status(1, 8, 12),
            Some(Battery {
                discharging: false,
                percent: 12
            })
        );
        assert_eq!(from_system_power_status(1, 128, 255), None);
        assert_eq!(from_system_power_status(255, 255, 255), None);
        assert_eq!(from_system_power_status(0, 1, 255), None);
    }

    #[test]
    fn iops_sources_map_state_and_capacity() {
        assert_eq!(
            iops_source("Battery Power", 3000, 6000),
            Some(Battery {
                discharging: true,
                percent: 50
            })
        );
        assert_eq!(
            iops_source("AC Power", 100, 100),
            Some(Battery {
                discharging: false,
                percent: 100
            })
        );
        assert_eq!(iops_source("Battery Power", 1, 0), None);
        assert_eq!(combine(std::iter::empty()), None);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    pub(crate) fn os_listing() -> String {
        #[cfg(target_os = "macos")]
        let (program, args) = ("pmset", &["-g", "assertions"][..]);
        #[cfg(target_os = "linux")]
        let (program, args) = ("systemd-inhibit", &["--list", "--no-pager"][..]);
        #[cfg(target_os = "windows")]
        let (program, args) = ("powercfg", &["/requests"][..]);
        let output = std::process::Command::new(program)
            .args(args)
            .output()
            .unwrap_or_else(|error| panic!("{program}: {error}"));
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    #[test]
    #[ignore = "takes a real OS sleep assertion; run on a host with --ignored --nocapture"]
    fn live_guard_is_listed_by_the_os_and_gone_after_drop() {
        let token = format!("qa-{}", std::process::id());
        let guard = SystemAwakeGuard::acquire(&token);
        assert!(holders().native.is_some(), "the OS refused the assertion");
        let held = os_listing();
        println!("=== while held ===\n{held}");
        assert!(held.contains(APP_NAME) && held.contains(&token));
        drop(guard);
        let released = os_listing();
        println!("=== after drop ===\n{released}");
        assert!(!released.contains(&token));
        println!("battery below 20%: {}", on_battery_below(20));
    }
}
