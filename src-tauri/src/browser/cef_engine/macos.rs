//! macOS: AppKit cannot host another process's view inside the Ferryx window, so the engine
//! keeps each tab's window borderless and ordered directly above the Ferryx window at the
//! pane's screen rectangle.

pub const ENGINE_EXE: &str = "ferryx_engine.app/Contents/MacOS/ferryx_engine";

/// Chromium's macOS notification bridge drives UNUserNotificationCenter under the engine's own
/// bundle id, so macOS asked to allow notifications for "Ferryx Browser Engine" (F3). Pages
/// already notify through Ferryx (the Notification shim and the engine's permission requests),
/// so the engine never shows OS notifications of its own.
pub const PLATFORM_SWITCHES: &[&str] = &["--disable-features=NativeNotifications"];

pub fn configure(command: &mut std::process::Command, parent: isize) {
    command.arg(format!("--ferryx-parent-window={parent}"));
}

/// The AppKit window number of a Ferryx window, which the engine orders its windows above.
pub fn window_number<R: tauri::Runtime>(window: &tauri::Window<R>) -> Option<isize> {
    let raw = window.ns_window().ok()?;
    // SAFETY: tauri hands out the window's live NSWindow, and this runs while it exists.
    let ns_window = unsafe { (raw as *const objc2_app_kit::NSWindow).as_ref() }?;
    Some(ns_window.windowNumber())
}

/// Another app's window may have come between the Ferryx window and the engine's windows:
/// returns true so the engine puts its shown windows back above.
pub fn repaint(_parent: isize, _window: Option<isize>) -> bool {
    true
}

/// Hides every shown regular application whose process is not in `keep`.
pub fn hide_applications_except(keep: &std::collections::HashSet<u32>) {
    use objc2_app_kit::{NSApplicationActivationPolicy, NSWorkspace};
    for app in NSWorkspace::sharedWorkspace().runningApplications().iter() {
        if app.activationPolicy() != NSApplicationActivationPolicy::Regular || app.isHidden() {
            continue;
        }
        // SAFETY: `processIdentifier` is a plain `pid_t` property of every NSRunningApplication
        // (objc2-app-kit only exposes it behind its `libc` feature).
        let pid: i32 = unsafe { objc2::msg_send![&*app, processIdentifier] };
        if u32::try_from(pid).is_ok_and(|pid| keep.contains(&pid)) {
            continue;
        }
        app.hide();
    }
}
