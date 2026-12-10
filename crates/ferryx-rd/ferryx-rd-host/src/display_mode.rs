//! Host display modes: listing, switching on a client's request, and restoring the original.
//!
//! A client may switch a host display to another mode, the way Parsec matches the host to the
//! viewer. The mode a display had before the first change is recorded on disk before the change
//! is applied, and every recorded display is put back when the last authenticated session ends.
//! A host that died with changes outstanding restores them the next time it binds.
//!
//! Backends: macOS CoreGraphics display modes, Windows `ChangeDisplaySettingsExW`, Linux
//! Hyprland (`hyprctl keyword monitor`) or X11 (`xrandr`). Other hosts report
//! [`DisplayModeError::Unsupported`].

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ferryx_rd_proto::{DisplayMode, DisplayModeStatus};
use thiserror::Error;
use tracing::warn;

const MIN_CUSTOM_WIDTH: u32 = 640;
const MIN_CUSTOM_HEIGHT: u32 = 360;
const MAX_CUSTOM_WIDTH: u32 = 7680;
const MAX_CUSTOM_HEIGHT: u32 = 4320;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DisplayModeError {
    #[error("this host cannot change display modes")]
    Unsupported,
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Failed(String),
}

impl DisplayModeError {
    pub fn status(&self) -> DisplayModeStatus {
        match self {
            Self::Unsupported => DisplayModeStatus::Unsupported,
            Self::Invalid(_) => DisplayModeStatus::InvalidRequest,
            Self::Failed(_) => DisplayModeStatus::Failed,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeSet {
    pub current: DisplayMode,
    pub modes: Vec<DisplayMode>,
    pub custom_allowed: bool,
}

/// Platform access to display modes, keyed by the display name `HostDisplayList` reports.
pub trait DisplayModeBackend: Send + Sync {
    fn modes(&self, display: &str) -> Result<ModeSet, DisplayModeError>;
    fn apply(&self, display: &str, mode: &DisplayMode) -> Result<(), DisplayModeError>;
}

/// The backend for the platform this host runs on.
pub fn platform_backend() -> Arc<dyn DisplayModeBackend> {
    Arc::new(PlatformBackend)
}

/// A backend for hosts without a physical display, such as synthetic test hosts.
pub struct UnsupportedBackend;

impl DisplayModeBackend for UnsupportedBackend {
    fn modes(&self, _display: &str) -> Result<ModeSet, DisplayModeError> {
        Err(DisplayModeError::Unsupported)
    }

    fn apply(&self, _display: &str, _mode: &DisplayMode) -> Result<(), DisplayModeError> {
        Err(DisplayModeError::Unsupported)
    }
}

#[derive(Default)]
struct RegistryState {
    sessions: usize,
    originals: BTreeMap<String, DisplayMode>,
}

/// Tracks which displays a client changed and what they ran before.
pub struct DisplayModeRegistry {
    backend: Arc<dyn DisplayModeBackend>,
    path: PathBuf,
    state: Mutex<RegistryState>,
}

impl DisplayModeRegistry {
    /// Opens the registry and restores every display a previous host process left changed.
    pub fn open(backend: Arc<dyn DisplayModeBackend>, path: PathBuf) -> Self {
        let originals = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Vec<StoredMode>>(&bytes)
                .map(|stored| stored.into_iter().map(StoredMode::into_entry).collect())
                .unwrap_or_else(|error| {
                    warn!(%error, path = %path.display(), "unreadable display mode restore file");
                    BTreeMap::new()
                }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => {
                warn!(%error, path = %path.display(), "cannot read display mode restore file");
                BTreeMap::new()
            }
        };
        let registry = Self {
            backend,
            path,
            state: Mutex::new(RegistryState {
                sessions: 0,
                originals,
            }),
        };
        registry.restore_all(&mut registry.state.lock().expect("display mode state poisoned"));
        registry
    }

    /// Registers one authenticated session. The returned lease restores every changed display
    /// when the last session drops its lease.
    pub fn join(self: &Arc<Self>) -> DisplayModeLease {
        self.state
            .lock()
            .expect("display mode state poisoned")
            .sessions += 1;
        DisplayModeLease(Arc::clone(self))
    }

    /// The modes `display` offers, with `changed` set while its original is still recorded.
    pub fn modes(&self, display: &str) -> Result<(ModeSet, bool), DisplayModeError> {
        let set = self.backend.modes(display)?;
        let changed = self
            .state
            .lock()
            .expect("display mode state poisoned")
            .originals
            .contains_key(display);
        Ok((set, changed))
    }

    /// Switches `display` to `mode`, or back to its original for [`DisplayMode::RESTORE`].
    pub fn change(&self, display: &str, mode: &DisplayMode) -> Result<(), DisplayModeError> {
        let mut state = self.state.lock().expect("display mode state poisoned");
        if mode.is_restore() {
            let Some(original) = state.originals.get(display).copied() else {
                return Ok(());
            };
            self.backend.apply(display, &original)?;
            state.originals.remove(display);
            self.save(&state);
            return Ok(());
        }
        let set = self.backend.modes(display)?;
        validate(&set, mode)?;
        if set.current == *mode {
            return Ok(());
        }
        // Record the original before touching the display, so a crash mid-change still
        // leaves something to restore.
        let recorded = !state.originals.contains_key(display);
        if recorded {
            state.originals.insert(display.to_owned(), set.current);
            self.save(&state);
        }
        if let Err(error) = self.backend.apply(display, mode) {
            if recorded {
                state.originals.remove(display);
                self.save(&state);
            }
            return Err(error);
        }
        if state.originals.get(display) == Some(mode) {
            // Picking the original mode by hand is a restore.
            state.originals.remove(display);
            self.save(&state);
        }
        Ok(())
    }

    fn leave(&self) {
        let mut state = self.state.lock().expect("display mode state poisoned");
        state.sessions = state.sessions.saturating_sub(1);
        if state.sessions == 0 {
            self.restore_all(&mut state);
        }
    }

    fn restore_all(&self, state: &mut RegistryState) {
        if state.originals.is_empty() {
            return;
        }
        state.originals.retain(|output, original| {
            match self.backend.apply(output, original) {
                Ok(()) => false,
                // A display that is gone cannot be restored now; keep it for the next attempt.
                Err(error) => {
                    warn!(%error, %output, "display mode restore failed");
                    true
                }
            }
        });
        self.save(state);
    }

    fn save(&self, state: &RegistryState) {
        let result = if state.originals.is_empty() {
            match fs::remove_file(&self.path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                other => other,
            }
        } else {
            let stored: Vec<_> = state
                .originals
                .iter()
                .map(|(display, mode)| StoredMode::from_entry(display, mode))
                .collect();
            self.path
                .parent()
                .map_or(Ok(()), fs::create_dir_all)
                .and_then(|()| {
                    fs::write(
                        &self.path,
                        serde_json::to_vec(&stored).expect("display modes serialize"),
                    )
                })
        };
        if let Err(error) = result {
            warn!(%error, path = %self.path.display(), "cannot persist display mode restore file");
        }
    }
}

/// Held by one authenticated session; see [`DisplayModeRegistry::join`].
pub struct DisplayModeLease(Arc<DisplayModeRegistry>);

impl Drop for DisplayModeLease {
    fn drop(&mut self) {
        self.0.leave();
    }
}

fn validate(set: &ModeSet, mode: &DisplayMode) -> Result<(), DisplayModeError> {
    if set.modes.contains(mode) {
        return Ok(());
    }
    if !set.custom_allowed {
        return Err(DisplayModeError::Invalid(format!(
            "{}x{} is not a mode this display offers",
            mode.width, mode.height
        )));
    }
    if !(MIN_CUSTOM_WIDTH..=MAX_CUSTOM_WIDTH).contains(&mode.width)
        || !(MIN_CUSTOM_HEIGHT..=MAX_CUSTOM_HEIGHT).contains(&mode.height)
        || mode.width % 2 != 0
        || mode.height % 2 != 0
    {
        return Err(DisplayModeError::Invalid(format!(
            "custom size {}x{} must be even and within {MIN_CUSTOM_WIDTH}x{MIN_CUSTOM_HEIGHT}..={MAX_CUSTOM_WIDTH}x{MAX_CUSTOM_HEIGHT}",
            mode.width, mode.height
        )));
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredMode {
    display: String,
    width: u32,
    height: u32,
    logical_width: u32,
    logical_height: u32,
    refresh_millihertz: u32,
}

impl StoredMode {
    fn from_entry(display: &str, mode: &DisplayMode) -> Self {
        Self {
            display: display.to_owned(),
            width: mode.width,
            height: mode.height,
            logical_width: mode.logical_width,
            logical_height: mode.logical_height,
            refresh_millihertz: mode.refresh_millihertz,
        }
    }

    fn into_entry(self) -> (String, DisplayMode) {
        (
            self.display,
            DisplayMode {
                width: self.width,
                height: self.height,
                logical_width: self.logical_width,
                logical_height: self.logical_height,
                refresh_millihertz: self.refresh_millihertz,
            },
        )
    }
}

fn sorted(mut modes: Vec<DisplayMode>) -> Vec<DisplayMode> {
    modes.sort_by(|a, b| {
        (b.width, b.height, b.logical_width, b.refresh_millihertz).cmp(&(
            a.width,
            a.height,
            a.logical_width,
            a.refresh_millihertz,
        ))
    });
    modes.dedup();
    modes.truncate(ferryx_rd_proto::MAX_DISPLAY_MODES);
    modes
}

struct PlatformBackend;

#[cfg(target_os = "macos")]
mod platform {
    use super::{sorted, DisplayModeError, ModeSet};
    use ferryx_rd_proto::DisplayMode;
    use objc2_core_foundation::{CFArray, CFBoolean, CFDictionary, CFRetained, CFString};
    use objc2_core_graphics::{
        kCGDisplayShowDuplicateLowResolutionModes, CGBeginDisplayConfiguration,
        CGCancelDisplayConfiguration, CGCompleteDisplayConfiguration,
        CGConfigureDisplayWithDisplayMode, CGConfigureOption, CGDirectDisplayID,
        CGDisplayConfigRef, CGDisplayCopyAllDisplayModes, CGDisplayCopyDisplayMode, CGDisplayMode,
    };

    fn display_id(display: &str) -> Result<CGDirectDisplayID, DisplayModeError> {
        display
            .parse()
            .map_err(|_| DisplayModeError::Invalid(format!("unknown display {display}")))
    }

    fn describe(mode: &CGDisplayMode) -> DisplayMode {
        let refresh = CGDisplayMode::refresh_rate(Some(mode));
        DisplayMode {
            width: CGDisplayMode::pixel_width(Some(mode)) as u32,
            height: CGDisplayMode::pixel_height(Some(mode)) as u32,
            logical_width: CGDisplayMode::width(Some(mode)) as u32,
            logical_height: CGDisplayMode::height(Some(mode)) as u32,
            refresh_millihertz: (refresh * 1000.0).round().max(0.0) as u32,
        }
    }

    /// Every desktop-usable mode, HiDPI and 1x alike.
    fn all_modes(id: CGDirectDisplayID) -> Vec<CFRetained<CGDisplayMode>> {
        // SAFETY: the key is a CoreGraphics constant; the dictionary maps CFString to CFBoolean
        // as `CGDisplayCopyAllDisplayModes` documents.
        let options = unsafe {
            let key: &CFString = kCGDisplayShowDuplicateLowResolutionModes;
            CFDictionary::<CFString, CFBoolean>::from_slices(&[key], &[CFBoolean::new(true)])
        };
        let options: &CFDictionary = options.as_ref();
        // SAFETY: `options` has the documented key and value types.
        let Some(array) = (unsafe { CGDisplayCopyAllDisplayModes(id, Some(options)) }) else {
            return Vec::new();
        };
        // SAFETY: `CGDisplayCopyAllDisplayModes` returns an array of CGDisplayMode values.
        let array = unsafe { CFRetained::cast_unchecked::<CFArray<CGDisplayMode>>(array) };
        array
            .iter()
            .filter(|mode| CGDisplayMode::is_usable_for_desktop_gui(Some(mode)))
            .collect()
    }

    pub(super) fn modes(display: &str) -> Result<ModeSet, DisplayModeError> {
        let id = display_id(display)?;
        let current = CGDisplayCopyDisplayMode(id)
            .ok_or_else(|| DisplayModeError::Invalid(format!("display {display} is not online")))?;
        Ok(ModeSet {
            current: describe(&current),
            modes: sorted(all_modes(id).iter().map(|mode| describe(mode)).collect()),
            custom_allowed: false,
        })
    }

    pub(super) fn apply(display: &str, wanted: &DisplayMode) -> Result<(), DisplayModeError> {
        let id = display_id(display)?;
        let mode = all_modes(id)
            .into_iter()
            .find(|mode| describe(mode) == *wanted)
            .ok_or_else(|| {
                DisplayModeError::Invalid(format!(
                    "{}x{} is not a mode display {display} offers",
                    wanted.width, wanted.height
                ))
            })?;
        let mut config: CGDisplayConfigRef = std::ptr::null_mut();
        // SAFETY: `config` is a valid out pointer; every path below completes or cancels it.
        unsafe {
            let error = CGBeginDisplayConfiguration(&mut config);
            if error.0 != 0 {
                return Err(DisplayModeError::Failed(format!(
                    "CGBeginDisplayConfiguration failed ({})",
                    error.0
                )));
            }
            let error = CGConfigureDisplayWithDisplayMode(config, id, Some(&mode), None);
            if error.0 != 0 {
                CGCancelDisplayConfiguration(config);
                return Err(DisplayModeError::Failed(format!(
                    "CGConfigureDisplayWithDisplayMode failed ({})",
                    error.0
                )));
            }
            // App-only: the system reverts the mode if this process exits without restoring.
            let error = CGCompleteDisplayConfiguration(config, CGConfigureOption::ForAppOnly);
            if error.0 != 0 {
                return Err(DisplayModeError::Failed(format!(
                    "CGCompleteDisplayConfiguration failed ({})",
                    error.0
                )));
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::{sorted, DisplayModeError, ModeSet};
    use ferryx_rd_proto::DisplayMode;
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{
        ChangeDisplaySettingsExW, EnumDisplaySettingsExW, CDS_TYPE, DEVMODEW,
        DISP_CHANGE_SUCCESSFUL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH,
        ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, ENUM_DISPLAY_SETTINGS_MODE,
    };

    fn wide(display: &str) -> Vec<u16> {
        display.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn setting(device: &[u16], index: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `device` is NUL-terminated and `mode` is sized for the call.
        unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(device.as_ptr()),
                index,
                &mut mode,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        }
        .as_bool()
        .then_some(mode)
    }

    fn describe(mode: &DEVMODEW) -> DisplayMode {
        DisplayMode {
            width: mode.dmPelsWidth,
            height: mode.dmPelsHeight,
            logical_width: mode.dmPelsWidth,
            logical_height: mode.dmPelsHeight,
            refresh_millihertz: mode.dmDisplayFrequency.saturating_mul(1000),
        }
    }

    pub(super) fn modes(display: &str) -> Result<ModeSet, DisplayModeError> {
        let device = wide(display);
        let current = setting(&device, ENUM_CURRENT_SETTINGS)
            .ok_or_else(|| DisplayModeError::Invalid(format!("unknown display {display}")))?;
        let mut modes = Vec::new();
        for index in 0.. {
            let Some(mode) = setting(&device, ENUM_DISPLAY_SETTINGS_MODE(index)) else {
                break;
            };
            // Only the current color depth and orientation: other depths are legacy modes.
            if mode.dmBitsPerPel == current.dmBitsPerPel
                && (mode.dmPelsWidth > mode.dmPelsHeight)
                    == (current.dmPelsWidth > current.dmPelsHeight)
            {
                modes.push(describe(&mode));
            }
        }
        Ok(ModeSet {
            current: describe(&current),
            modes: sorted(modes),
            custom_allowed: false,
        })
    }

    pub(super) fn apply(display: &str, wanted: &DisplayMode) -> Result<(), DisplayModeError> {
        let device = wide(display);
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            dmFields: DM_PELSWIDTH | DM_PELSHEIGHT,
            dmPelsWidth: wanted.width,
            dmPelsHeight: wanted.height,
            ..Default::default()
        };
        if wanted.refresh_millihertz > 0 {
            mode.dmFields |= DM_DISPLAYFREQUENCY;
            mode.dmDisplayFrequency = wanted.refresh_millihertz.div_ceil(1000);
        }
        // Flags 0: change the mode dynamically without writing it to the registry, so a
        // reboot also returns to the user's own mode.
        // SAFETY: `device` is NUL-terminated and `mode` is a fully initialized DEVMODEW.
        let result = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(device.as_ptr()),
                Some(&mode),
                None,
                CDS_TYPE(0),
                None,
            )
        };
        if result == DISP_CHANGE_SUCCESSFUL {
            Ok(())
        } else {
            Err(DisplayModeError::Failed(format!(
                "ChangeDisplaySettingsExW returned {}",
                result.0
            )))
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{parse_hyprland_monitor, parse_xrandr, xrandr_output, DisplayModeError, ModeSet};
    use ferryx_rd_proto::DisplayMode;
    use std::process::Command;

    enum Compositor {
        Hyprland(Option<String>, serde_json::Value),
        X11(String),
    }

    fn compositor() -> Result<Compositor, DisplayModeError> {
        if let Some((signature, monitors)) = crate::session::hyprland_live_instance() {
            return Ok(Compositor::Hyprland(signature, monitors));
        }
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        match std::env::var("DISPLAY") {
            Ok(display) if !display.trim().is_empty() && !wayland => Ok(Compositor::X11(display)),
            _ => Err(DisplayModeError::Unsupported),
        }
    }

    fn run(mut command: Command) -> Result<String, DisplayModeError> {
        let output = command
            .output()
            .map_err(|error| DisplayModeError::Failed(error.to_string()))?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        if output.status.success() {
            Ok(stdout)
        } else {
            Err(DisplayModeError::Failed(format!(
                "{}{}",
                stdout.trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            )))
        }
    }

    fn xrandr(display: &str) -> Result<String, DisplayModeError> {
        let mut command = Command::new("xrandr");
        command.env("DISPLAY", display).arg("--query");
        run(command)
    }

    fn hyprland_monitor<'a>(
        monitors: &'a serde_json::Value,
        display: &str,
    ) -> Result<&'a serde_json::Value, DisplayModeError> {
        monitors
            .as_array()
            .and_then(|all| {
                all.iter()
                    .find(|m| m.get("name").and_then(serde_json::Value::as_str) == Some(display))
            })
            .ok_or_else(|| DisplayModeError::Invalid(format!("unknown output {display}")))
    }

    pub(super) fn modes(display: &str) -> Result<ModeSet, DisplayModeError> {
        match compositor()? {
            Compositor::Hyprland(_, monitors) => {
                parse_hyprland_monitor(hyprland_monitor(&monitors, display)?)
            }
            Compositor::X11(x_display) => {
                let outputs = parse_xrandr(&xrandr(&x_display)?);
                let (_, set) =
                    xrandr_output(&outputs, display).ok_or(DisplayModeError::Unsupported)?;
                Ok(set.clone())
            }
        }
    }

    pub(super) fn apply(display: &str, mode: &DisplayMode) -> Result<(), DisplayModeError> {
        match compositor()? {
            Compositor::Hyprland(signature, monitors) => {
                let monitor = hyprland_monitor(&monitors, display)?;
                let x = monitor
                    .get("x")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0);
                let y = monitor
                    .get("y")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0);
                let scale = monitor
                    .get("scale")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(1.0);
                let rule = format!(
                    "{display},{}x{}@{:.2},{x}x{y},{scale}",
                    mode.width,
                    mode.height,
                    f64::from(mode.refresh_millihertz) / 1000.0
                );
                let mut command = Command::new("hyprctl");
                match &signature {
                    Some(signature) => {
                        command.arg("-i").arg(signature);
                    }
                    None => {
                        command.env_remove("HYPRLAND_INSTANCE_SIGNATURE");
                    }
                }
                command.args(["keyword", "monitor", &rule]);
                let reply = run(command)?;
                if reply.trim() == "ok" {
                    Ok(())
                } else {
                    Err(DisplayModeError::Failed(format!(
                        "hyprctl rejected {rule}: {}",
                        reply.trim()
                    )))
                }
            }
            Compositor::X11(x_display) => {
                let outputs = parse_xrandr(&xrandr(&x_display)?);
                let (output, _) =
                    xrandr_output(&outputs, display).ok_or(DisplayModeError::Unsupported)?;
                let mut command = Command::new("xrandr");
                command
                    .env("DISPLAY", &x_display)
                    .args(["--output", output, "--mode"])
                    .arg(format!("{}x{}", mode.width, mode.height));
                if mode.refresh_millihertz > 0 {
                    command.arg("--rate").arg(format!(
                        "{:.2}",
                        f64::from(mode.refresh_millihertz) / 1000.0
                    ));
                }
                run(command).map(|_| ())
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
mod platform {
    use super::{DisplayModeError, ModeSet};
    use ferryx_rd_proto::DisplayMode;

    pub(super) fn modes(_display: &str) -> Result<ModeSet, DisplayModeError> {
        Err(DisplayModeError::Unsupported)
    }

    pub(super) fn apply(_display: &str, _mode: &DisplayMode) -> Result<(), DisplayModeError> {
        Err(DisplayModeError::Unsupported)
    }
}

impl DisplayModeBackend for PlatformBackend {
    fn modes(&self, display: &str) -> Result<ModeSet, DisplayModeError> {
        platform::modes(display)
    }

    fn apply(&self, display: &str, mode: &DisplayMode) -> Result<(), DisplayModeError> {
        platform::apply(display, mode)
    }
}

#[cfg(any(target_os = "linux", test))]
fn millihertz(hz: f64) -> u32 {
    (hz * 1000.0).round().max(0.0) as u32
}

/// Reads one `hyprctl monitors -j` entry. Headless outputs list no modes and take any size.
#[cfg(any(target_os = "linux", test))]
fn parse_hyprland_monitor(monitor: &serde_json::Value) -> Result<ModeSet, DisplayModeError> {
    let number = |key: &str| monitor.get(key).and_then(serde_json::Value::as_f64);
    let scale = number("scale").filter(|s| *s > 0.0).unwrap_or(1.0);
    let logical = |pixels: u32| (f64::from(pixels) / scale).round() as u32;
    let width = number("width").unwrap_or(0.0) as u32;
    let height = number("height").unwrap_or(0.0) as u32;
    if width == 0 || height == 0 {
        return Err(DisplayModeError::Invalid("output reports no size".into()));
    }
    let current = DisplayMode {
        width,
        height,
        logical_width: logical(width),
        logical_height: logical(height),
        refresh_millihertz: millihertz(number("refreshRate").unwrap_or(0.0)),
    };
    let modes: Vec<DisplayMode> = monitor
        .get("availableModes")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .filter_map(|text| {
            let (size, rate) = text.split_once('@').unwrap_or((text, "0"));
            let (w, h) = size.split_once('x')?;
            let (w, h): (u32, u32) = (w.parse().ok()?, h.parse().ok()?);
            let hz: f64 = rate.trim_end_matches("Hz").parse().ok()?;
            Some(DisplayMode {
                width: w,
                height: h,
                logical_width: logical(w),
                logical_height: logical(h),
                refresh_millihertz: millihertz(hz),
            })
        })
        .collect();
    let custom_allowed = modes.is_empty();
    Ok(ModeSet {
        current,
        modes: sorted(modes),
        custom_allowed,
    })
}

/// One connected output from `xrandr --query`.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct XrandrOutput {
    name: String,
    primary: bool,
    set: ModeSet,
}

#[cfg(any(target_os = "linux", test))]
fn parse_xrandr(text: &str) -> Vec<XrandrOutput> {
    let mut outputs: Vec<XrandrOutput> = Vec::new();
    let mut current: Option<(String, bool, Vec<DisplayMode>, Option<DisplayMode>)> = None;
    let finish = |entry: Option<(String, bool, Vec<DisplayMode>, Option<DisplayMode>)>,
                  outputs: &mut Vec<XrandrOutput>| {
        if let Some((name, primary, modes, Some(active))) = entry {
            outputs.push(XrandrOutput {
                name,
                primary,
                set: ModeSet {
                    current: active,
                    modes: sorted(modes),
                    custom_allowed: false,
                },
            });
        }
    };
    for line in text.lines() {
        if !line.starts_with(char::is_whitespace) {
            finish(current.take(), &mut outputs);
            let mut words = line.split_whitespace();
            let (Some(name), Some("connected")) = (words.next(), words.next()) else {
                continue;
            };
            current = Some((
                name.to_owned(),
                line.contains(" primary "),
                Vec::new(),
                None,
            ));
            continue;
        }
        let Some((_, _, modes, active)) = current.as_mut() else {
            continue;
        };
        let mut words = line.split_whitespace();
        let Some((w, h)) = words.next().and_then(|size| size.split_once('x')) else {
            continue;
        };
        let (Ok(width), Ok(height)) = (w.parse::<u32>(), h.parse::<u32>()) else {
            continue;
        };
        for rate in words {
            let marked = rate.contains('*');
            let Ok(hz) = rate.trim_end_matches(['*', '+']).parse::<f64>() else {
                continue;
            };
            let mode = DisplayMode {
                width,
                height,
                logical_width: width,
                logical_height: height,
                refresh_millihertz: millihertz(hz),
            };
            modes.push(mode);
            if marked {
                *active = Some(mode);
            }
        }
    }
    finish(current.take(), &mut outputs);
    outputs
}

/// The xrandr output behind a host display name; a single-display X11 host names its display
/// after the machine, so an unknown name falls back to the primary output.
#[cfg(any(target_os = "linux", test))]
fn xrandr_output<'a>(outputs: &'a [XrandrOutput], display: &str) -> Option<(&'a str, &'a ModeSet)> {
    outputs
        .iter()
        .find(|output| output.name == display)
        .or_else(|| outputs.iter().find(|output| output.primary))
        .or_else(|| outputs.first())
        .map(|output| (output.name.as_str(), &output.set))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    fn mode(width: u32, height: u32) -> DisplayMode {
        DisplayMode {
            width,
            height,
            logical_width: width,
            logical_height: height,
            refresh_millihertz: 60_000,
        }
    }

    #[derive(Default)]
    struct FakeBackend {
        current: StdMutex<BTreeMap<String, DisplayMode>>,
        applied: StdMutex<Vec<(String, DisplayMode)>>,
        fail_apply: StdMutex<bool>,
    }

    impl FakeBackend {
        fn with(display: &str, current: DisplayMode) -> Arc<Self> {
            let backend = Self::default();
            backend
                .current
                .lock()
                .unwrap()
                .insert(display.to_owned(), current);
            Arc::new(backend)
        }

        fn current(&self, display: &str) -> DisplayMode {
            self.current.lock().unwrap()[display]
        }
    }

    impl DisplayModeBackend for FakeBackend {
        fn modes(&self, display: &str) -> Result<ModeSet, DisplayModeError> {
            Ok(ModeSet {
                current: self.current(display),
                modes: vec![mode(3840, 2160), mode(2560, 1440), mode(1920, 1080)],
                custom_allowed: false,
            })
        }

        fn apply(&self, display: &str, mode: &DisplayMode) -> Result<(), DisplayModeError> {
            if *self.fail_apply.lock().unwrap() {
                return Err(DisplayModeError::Failed("driver refused".into()));
            }
            self.applied
                .lock()
                .unwrap()
                .push((display.to_owned(), *mode));
            self.current
                .lock()
                .unwrap()
                .insert(display.to_owned(), *mode);
            Ok(())
        }
    }

    fn registry(backend: &Arc<FakeBackend>, dir: &tempfile::TempDir) -> Arc<DisplayModeRegistry> {
        Arc::new(DisplayModeRegistry::open(
            Arc::clone(backend) as Arc<dyn DisplayModeBackend>,
            dir.path().join("display-modes.json"),
        ))
    }

    #[test]
    fn last_session_leaving_restores_the_original_mode() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FakeBackend::with("1", mode(3840, 2160));
        let registry = registry(&backend, &dir);
        let first = registry.join();
        let second = registry.join();

        registry.change("1", &mode(1920, 1080)).unwrap();
        assert_eq!(backend.current("1"), mode(1920, 1080));
        assert!(registry.modes("1").unwrap().1, "changed display is flagged");
        assert!(dir.path().join("display-modes.json").exists());

        drop(first);
        assert_eq!(
            backend.current("1"),
            mode(1920, 1080),
            "another session is still on"
        );
        drop(second);
        assert_eq!(backend.current("1"), mode(3840, 2160));
        assert!(!registry.modes("1").unwrap().1);
        assert!(!dir.path().join("display-modes.json").exists());
    }

    #[test]
    fn a_second_change_keeps_the_first_original() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FakeBackend::with("1", mode(3840, 2160));
        let registry = registry(&backend, &dir);
        let lease = registry.join();
        registry.change("1", &mode(1920, 1080)).unwrap();
        registry.change("1", &mode(2560, 1440)).unwrap();
        registry.change("1", &DisplayMode::RESTORE).unwrap();
        assert_eq!(backend.current("1"), mode(3840, 2160));
        assert!(!registry.modes("1").unwrap().1);
        drop(lease);
        assert_eq!(
            backend.applied.lock().unwrap().len(),
            3,
            "nothing left to restore"
        );
    }

    #[test]
    fn unknown_modes_are_rejected_without_touching_the_display() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FakeBackend::with("1", mode(3840, 2160));
        let registry = registry(&backend, &dir);
        let error = registry.change("1", &mode(1000, 700)).unwrap_err();
        assert_eq!(error.status(), DisplayModeStatus::InvalidRequest);
        assert!(backend.applied.lock().unwrap().is_empty());
        assert!(!dir.path().join("display-modes.json").exists());
    }

    #[test]
    fn a_failed_change_forgets_the_original_it_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FakeBackend::with("1", mode(3840, 2160));
        let registry = registry(&backend, &dir);
        *backend.fail_apply.lock().unwrap() = true;
        let error = registry.change("1", &mode(1920, 1080)).unwrap_err();
        assert_eq!(error.status(), DisplayModeStatus::Failed);
        assert!(!registry.modes("1").unwrap().1);
        assert!(!dir.path().join("display-modes.json").exists());
    }

    #[test]
    fn opening_restores_what_a_dead_host_left_changed() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FakeBackend::with("1", mode(3840, 2160));
        {
            let registry = registry(&backend, &dir);
            let lease = registry.join();
            registry.change("1", &mode(1920, 1080)).unwrap();
            // A crashed host never drops its lease.
            std::mem::forget(lease);
        }
        assert_eq!(backend.current("1"), mode(1920, 1080));
        let reopened = registry(&backend, &dir);
        assert_eq!(backend.current("1"), mode(3840, 2160));
        assert!(!reopened.modes("1").unwrap().1);
        assert!(!dir.path().join("display-modes.json").exists());
    }

    #[test]
    fn custom_sizes_need_a_host_that_allows_them() {
        let fixed = ModeSet {
            current: mode(1920, 1080),
            modes: vec![mode(1920, 1080)],
            custom_allowed: false,
        };
        assert!(validate(&fixed, &mode(1600, 900)).is_err());
        let open = ModeSet {
            custom_allowed: true,
            ..fixed
        };
        assert!(validate(&open, &mode(1600, 900)).is_ok());
        assert!(validate(&open, &mode(1601, 900)).is_err());
        assert!(validate(&open, &mode(8000, 900)).is_err());
    }

    #[test]
    fn hyprland_monitor_lists_modes_and_marks_headless_outputs_custom() {
        let monitor = serde_json::json!({
            "name": "DP-1", "width": 2560, "height": 1440, "refreshRate": 143.97,
            "scale": 1.25, "x": 0, "y": 0,
            "availableModes": ["2560x1440@143.97Hz", "1920x1080@60.00Hz", "bogus"]
        });
        let set = parse_hyprland_monitor(&monitor).unwrap();
        assert!(!set.custom_allowed);
        assert_eq!(set.current.refresh_millihertz, 143_970);
        assert_eq!(
            (set.current.logical_width, set.current.logical_height),
            (2048, 1152)
        );
        assert_eq!(set.modes.len(), 2);
        assert_eq!((set.modes[0].width, set.modes[0].height), (2560, 1440));

        let headless = serde_json::json!({
            "name": "HEADLESS-2", "width": 1920, "height": 1080, "refreshRate": 60.0,
            "scale": 1.0, "availableModes": []
        });
        assert!(parse_hyprland_monitor(&headless).unwrap().custom_allowed);
    }

    #[test]
    fn xrandr_query_yields_connected_outputs_with_the_active_mode() {
        let text = "\
Screen 0: minimum 8 x 8, current 1920 x 1080, maximum 32767 x 32767
HDMI-1 connected primary 1920x1080+0+0 (normal left inverted right) 527mm x 296mm
   1920x1080     60.00*+  59.94    50.00
   1280x720      60.00    59.94
   1920x1080i    60.00    59.94
DP-1 disconnected (normal left inverted right x axis y axis)
DP-2 connected 2560x1440+1920+0 (normal) 597mm x 336mm
   2560x1440    143.97*+  59.95
";
        let outputs = parse_xrandr(text);
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0].name, "HDMI-1");
        assert!(outputs[0].primary);
        assert_eq!(outputs[0].set.current, mode(1920, 1080));
        assert_eq!(outputs[0].set.modes.len(), 5);
        assert_eq!(outputs[1].set.current.refresh_millihertz, 143_970);
        assert_eq!(xrandr_output(&outputs, "DP-2").unwrap().0, "DP-2");
        assert_eq!(xrandr_output(&outputs, "my-host").unwrap().0, "HDMI-1");
    }
}
