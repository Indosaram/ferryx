//! Linux. X11, and XWayland when Ferryx runs with `GDK_BACKEND=x11`: the engine reparents each
//! tab's window into the Ferryx toplevel X window and places it there in pixels, as on Windows.
//! A native Wayland Ferryx window has no X window id and another client's surface cannot be
//! placed inside it, so there the engine paints its tabs off screen and Ferryx shows the frames
//! on a `wl_subsurface` over each pane (`wayland_osr.rs`). Only when the compositor lacks what
//! that needs do those sessions keep browser tabs on the system webview (see [`engine_parent`]
//! and `EngineStatus::Installed::inactive`).

use raw_window_handle::{HasWindowHandle, RawWindowHandle};

pub use super::wayland_osr::OffscreenUnavailable;

pub const ENGINE_EXE: &str = "ferryx_engine";

/// Switches every Linux engine (windowed desktop, Wayland OSR, and headless daemon) gets.
///
/// `--password-store=basic` forces Chromium's `os_crypt_linux` to use the exact same cookie
/// encryption key source whether launched from a graphical desktop session (with D-Bus GNOME
/// Keyring / KWallet) or from a headless daemon (systemd / SSH without an unlocked keyring).
/// Without this, daemon-written and desktop-written cookies use incompatible encryption keys
/// (`v10` vs `v11`) and cannot be decrypted across profile handover. Profile directories are
/// created with owner-only (`0700`) permissions on Unix.
pub const PLATFORM_SWITCHES: &[&str] = &["--password-store=basic"];

/// The engine "parent" of a native Wayland session: no window, tabs paint off screen.
pub const OFFSCREEN_PARENT: isize = 0;

/// Why an installed engine cannot run in this session, shown in Settings.
pub const WAYLAND_REASON: &str = "wayland-session";

/// What the pane says when a tab falls back to the system webview because of Wayland. The UI
/// prefixes it with "Chromium could not open this tab, so it uses the system browser engine: ".
pub const WAYLAND_FALLBACK_MESSAGE: &str =
    "this Wayland compositor cannot show off-screen Chromium tabs (see Settings > Browser). Start Ferryx with GDK_BACKEND=x11 to use Chromium.";

pub fn configure(command: &mut std::process::Command, parent: isize) {
    if parent == OFFSCREEN_PARENT {
        command.arg(super::OSR_SWITCH);
    } else {
        command.arg(format!("--ferryx-parent-xid={parent}"));
    }
}

/// Switches every Linux engine (windowed or headless) needs for its layout: none.
pub fn configure_launch(_command: &mut std::process::Command, _engine_dir: &std::path::Path) {}

/// What the engine of `window` is started with: its X window id, or [`OFFSCREEN_PARENT`] on a
/// native Wayland window that can show off-screen tabs. The error says why neither works.
pub fn engine_parent<R: tauri::Runtime>(
    window: &tauri::Window<R>,
) -> Result<isize, OffscreenUnavailable> {
    if let Some(xid) = parent_xid(window) {
        return Ok(xid);
    }
    // An engine installed before off-screen tabs ignores `--ferryx-osr`.
    use tauri::Manager as _;
    let engine_too_old = crate::ipc::browser::engine_data_dir(window.app_handle())
        .ok()
        .and_then(|data| super::engine_dir(&data))
        .is_some_and(|dir| !crate::browser::engine_install::supports_offscreen(&dir));
    if engine_too_old {
        return Err(OffscreenUnavailable::EngineTooOld);
    }
    super::wayland_osr::support(window).map(|()| OFFSCREEN_PARENT)
}

/// The X window id of a Ferryx window, or `None` on a native Wayland window.
pub fn parent_xid<R: tauri::Runtime>(window: &tauri::Window<R>) -> Option<isize> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Xlib(handle) => isize::try_from(handle.window).ok().filter(|xid| *xid > 0),
        RawWindowHandle::Xcb(handle) => Some(handle.window.get() as isize),
        _ => None,
    }
}

/// The webview can restack its own X subwindows over the engine's: returns true so the engine
/// raises its shown windows again.
pub fn repaint(_parent: isize, _window: Option<isize>) -> bool {
    true
}

#[link(name = "X11")]
unsafe extern "C" {
    fn XOpenDisplay(name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
    fn XSetInputFocus(
        display: *mut std::ffi::c_void,
        focus: std::ffi::c_ulong,
        revert_to: std::ffi::c_int,
        time: std::ffi::c_ulong,
    ) -> std::ffi::c_int;
    fn XFlush(display: *mut std::ffi::c_void) -> std::ffi::c_int;
}

thread_local! {
    /// A connection of Ferryx's own for focus requests, opened on the main thread on first use;
    /// window ids are server-wide, so it can focus the toplevel GTK created.
    static FOCUS_DISPLAY: std::cell::Cell<*mut std::ffi::c_void> = const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// Moves X keyboard focus to the Ferryx toplevel `xid`, away from an engine child window.
pub fn take_x_focus(xid: isize) {
    const REVERT_TO_PARENT: std::ffi::c_int = 2;
    FOCUS_DISPLAY.with(|cell| {
        if cell.get().is_null() {
            // SAFETY: a null name opens $DISPLAY; the connection lives for the process.
            cell.set(unsafe { XOpenDisplay(std::ptr::null()) });
        }
        let display = cell.get();
        if display.is_null() {
            tracing::warn!("no X display to move keyboard focus back to Ferryx");
            return;
        }
        // SAFETY: `xid` is the live Ferryx toplevel on this server (`parent_xid`).
        unsafe {
            XSetInputFocus(display, xid as std::ffi::c_ulong, REVERT_TO_PARENT, 0);
            XFlush(display);
        }
    });
}
