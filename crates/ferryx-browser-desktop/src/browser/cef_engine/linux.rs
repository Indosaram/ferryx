//! Desktop Linux window inspection and X11 focus handoff for the Chromium (CEF) engine.
//!
//! Pure Linux launch constants and configuration live in `ferryx_browser_host::browser::cef_engine`.

use raw_window_handle::{HasWindowHandle, RawWindowHandle};

pub use super::wayland_osr::OffscreenUnavailable;

/// What the engine of `window` is started with: its X window id, or [`super::OFFSCREEN_PARENT`]
/// on a native Wayland window that can show off-screen tabs. The error says why neither works.
pub fn engine_parent<R: tauri::Runtime>(
    window: &tauri::Window<R>,
) -> Result<isize, OffscreenUnavailable> {
    if let Some(xid) = parent_xid(window) {
        return Ok(xid);
    }
    // An engine installed before off-screen tabs ignores `--ferryx-osr`.
    use tauri::Manager as _;
    let engine_too_old = crate::browser::data_paths::app_data_root(window.app_handle())
        .ok()
        .and_then(|data| super::engine_dir(&data))
        .is_some_and(|dir| !crate::browser::engine_install::supports_offscreen(&dir));
    if engine_too_old {
        return Err(OffscreenUnavailable::EngineTooOld);
    }
    super::wayland_osr::support(window).map(|()| {
        super::ensure_wayland_osr_hooks();
        super::OFFSCREEN_PARENT
    })
}

/// The X window id of a Ferryx window, or `None` on a native Wayland window.
pub fn parent_xid<R: tauri::Runtime>(window: &tauri::Window<R>) -> Option<isize> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Xlib(handle) => isize::try_from(handle.window).ok().filter(|xid| *xid > 0),
        RawWindowHandle::Xcb(handle) => Some(handle.window.get() as isize),
        _ => None,
    }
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
