//! macOS: AppKit cannot host another process's view inside the Ferryx window, so the engine
//! keeps each tab's window borderless and ordered directly above the Ferryx window at the
//! pane's screen rectangle.

pub const ENGINE_EXE: &str = "ferryx_engine.app/Contents/MacOS/ferryx_engine";

const ENGINE_BUNDLE: &str = "ferryx_engine.app";
const CEF_FRAMEWORK: &str = "Contents/Frameworks/Chromium Embedded Framework.framework";

/// Switches every macOS engine (windowed desktop and headless daemon) gets:
/// - `--disable-features=NativeNotifications`: Chromium's macOS notification bridge drives
///   `UNUserNotificationCenter` under the engine's own bundle id, so macOS asked to allow
///   notifications for "Ferryx Browser Engine" (F3). Pages notify through Ferryx instead.
/// - `--use-mock-keychain`: matches `ferryx_engine`'s `MAC_MOCK_KEYCHAIN_SWITCH` so desktop
///   and headless daemon launches explicitly advertise the same deterministic cookie-encryption
///   key source without prompting the login keychain.
pub const PLATFORM_SWITCHES: &[&str] = &[
    "--disable-features=NativeNotifications",
    "--use-mock-keychain",
];

pub fn configure(command: &mut std::process::Command, parent: isize) {
    command.arg(format!("--ferryx-parent-window={parent}"));
}

/// Switches every macOS engine (windowed or headless) needs to locate its own bundle.
///
/// Installed engines live under `<app_data_dir>/browser-engine/...`, and on macOS Tauri's app
/// data directory is named after the bundle identifier (`com.ferryx.app`). Without explicit
/// switches, CEF's `GetMainBundlePath` falls back to Chromium's `base::apple::GetAppBundlePath`,
/// which scans from the filesystem root and returns `.../com.ferryx.app` instead of
/// `ferryx_engine.app`, causing `SetOverrideFrameworkBundlePath` to abort with `SIGTRAP`.
/// CEF forwards both switches to helper subprocesses.
pub fn configure_launch(command: &mut std::process::Command, engine_dir: &std::path::Path) {
    let root = if engine_dir.is_absolute() {
        engine_dir.to_path_buf()
    } else {
        std::path::absolute(engine_dir).unwrap_or_else(|_| engine_dir.to_path_buf())
    };
    let bundle = root.join(ENGINE_BUNDLE);
    let framework = bundle.join(CEF_FRAMEWORK);
    let mut main_bundle = std::ffi::OsString::from("--main-bundle-path=");
    main_bundle.push(&bundle);
    let mut framework_dir = std::ffi::OsString::from("--framework-dir-path=");
    framework_dir.push(&framework);
    command.arg(main_bundle).arg(framework_dir);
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
