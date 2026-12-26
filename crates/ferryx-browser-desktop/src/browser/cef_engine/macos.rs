//! Desktop macOS window inspection for the Chromium (CEF) engine.
//!
//! Pure macOS launch configuration lives in `ferryx_browser_host::browser::cef_engine`.

/// The AppKit window number of a Ferryx window, which the engine orders its windows above.
pub fn window_number<R: tauri::Runtime>(window: &tauri::Window<R>) -> Option<isize> {
    let raw = window.ns_window().ok()?;
    // SAFETY: tauri hands out the window's live NSWindow, and this runs while it exists.
    let ns_window = unsafe { (raw as *const objc2_app_kit::NSWindow).as_ref() }?;
    Some(ns_window.windowNumber())
}
