//! Linux engine launch configuration (windowed X11/XWayland or off-screen Wayland/headless).
//!
//! Desktop-only window inspection (`engine_parent`, `parent_xid`, `take_x_focus`) and the
//! Wayland subsurface presenter (`wayland_osr`) live in `ferryx` (`src-tauri`).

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

/// The webview can restack its own X subwindows over the engine's: returns true so the engine
/// raises its shown windows again.
pub fn repaint(_parent: isize, _window: Option<isize>) -> bool {
    true
}
