// The QA barrier's hold/settle stages carry futures that hold Tauri's managed
// `NativeTerminalSurfaceHostState` across an `await`, so the compiler must prove
// that managed state `Sync` through the whole WGPU object graph
// (`NumericDimension` -> `InterfaceVar` -> ... -> `ResourceState`). That
// derivation is deep enough to overflow the default limit of 128 and fail
// `cargo build --features local-split-qa` with
// `E0275: overflow evaluating the requirement validation::NumericDimension: Sync`
// while `cargo check` passes. The bound is a compile-time resolution depth, not
// runtime behaviour, and a normal build reaches none of this code.
// The Send/Sync auto-trait check of the remote server startup future also exceeds the default
// depth of 128; 512 covers both.
#![recursion_limit = "512"]

pub mod account;
pub mod agent_accounts;
pub mod agent_control;
pub use ferryx_agent_detect as agent_detect;
pub mod agent_history;
pub mod agent_transcript;
pub mod attribution;
pub mod browser;
pub mod cli;
pub mod clipboard_image;
#[cfg(feature = "cloud-host")]
pub mod cloud_host;
pub mod daemon;
pub mod dag;
pub mod host_boot;
#[cfg(feature = "hub")]
pub mod hub_runtime;
#[cfg(not(feature = "hub"))]
#[path = "hub_runtime/disabled.rs"]
pub mod hub_runtime;
pub mod ipc;
#[cfg(all(feature = "desktop", target_os = "linux"))]
pub mod linux_file_drop;
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub mod macos_file_drop;
pub mod mcp;
pub mod native_terminal;
pub mod notification;
pub mod paired_host;
pub mod permissions;
pub mod platform_accent;
pub mod power;
/// Front end of the remote desktop host, reached as `ferryx rd-host`.
#[cfg(feature = "remote-desktop")]
pub mod rd_host;
#[cfg(all(feature = "desktop", feature = "remote-desktop"))]
mod rd_input_capture;
pub mod remote;
pub use ferryx_foundation::scoped_contracts;
pub mod session;
#[cfg(all(feature = "desktop", any(target_os = "macos", test)))]
mod shortcut_dispatch;
pub mod ssh;
#[cfg(feature = "hub")]
pub mod supervisor_checkpoint;
#[cfg(feature = "hub")]
pub use ferryx_hub_runtime::supervisor_final_release;
#[cfg(feature = "hub")]
pub use ferryx_hub_runtime::supervisor_move;
#[cfg(feature = "hub")]
pub use ferryx_hub_runtime::supervisor_takeover;
#[cfg(feature = "desktop")]
pub mod system_file_drop;
pub mod terminal;
#[cfg(test)]
pub(crate) mod test_support;
pub mod theme;
#[cfg(feature = "desktop")]
pub mod tray;
pub use ferryx_foundation::util;
pub mod vault;
#[cfg(feature = "desktop")]
pub mod watchdog;
pub mod webview_recovery;
#[cfg(feature = "desktop")]
pub mod window_registry;
pub mod worktree;

#[cfg(feature = "desktop")]
use crate::daemon::DaemonClient;
#[cfg(all(target_os = "windows", feature = "native-terminal"))]
use crate::native_terminal::platform::windows_focus::install_windows_terminal_focus_monitor;
#[cfg(feature = "native-terminal")]
use crate::native_terminal::surface_host::NativeTerminalSurfaceHostState;
#[cfg(all(target_os = "macos", feature = "native-terminal"))]
use crate::native_terminal::surface_host::NATIVE_TERMINAL_FOCUS_EVENT;
#[cfg(feature = "desktop")]
use ipc::*;
#[cfg(feature = "desktop")]
use notification::{DesktopNotificationActor, NotificationActivations};
#[cfg(feature = "desktop")]
use std::sync::Arc;
#[cfg(feature = "desktop")]
use tauri::{Emitter, Manager};
#[cfg(feature = "desktop")]
use worktree::WorkspaceRegistry;

pub use fd_limit::{
    file_descriptor_limit_target, raise_file_descriptor_limit, FILE_DESCRIPTOR_LIMIT_CAP,
};
pub use ferryx_foundation::fd_limit;
pub use ferryx_remote_core::install_crypto_provider;

pub use ferryx_foundation::runtime_config;
pub use runtime_config::{
    runtime_worker_threads, RUNTIME_BLOCKING_KEEP_ALIVE, RUNTIME_MAX_BLOCKING_THREADS,
};

/// Raises the soft descriptor limit before a test binary reaches `main`.
///
/// `cargo test --lib` links this library into an executable whose `main` belongs to libtest, not
/// to a Ferryx entry point (`cli/dispatch.rs`), so nothing on a test run calls
/// [`raise_file_descriptor_limit`](raise_file_descriptor_limit)
/// and the suite keeps launchd's soft limit of 256. A suite that runs thousands of cases four at
/// a time, each holding sockets, pipes and PTY masters, exhausts that in the first few hundred and
/// every later `open`/`spawn` fails with EMFILE: on 2026-11-18 at origin/main 558 of 705 failures
/// in `cargo test --lib` were `Os { code: 24, "Too many open files" }`, including 29 PTY cases
/// that die while building their runtime, before any assertion of theirs runs.
///
/// Darwin calls `__mod_init_func` entries from dyld before `main`, which is the only hook that
/// precedes every test without naming a constructor the tests must remember to call; the
/// `ctor` crate does the same thing, and hand-writing it avoids taking a dependency on the
/// library the production build already inherits transitively. Linux does not need it: its
/// default soft limit is 1024 and the suite passes there in CI.
#[cfg(all(test, target_os = "macos"))]
mod test_descriptor_limit {
    extern "C" fn raise_on_start() {
        super::raise_file_descriptor_limit();
    }

    #[used]
    // The spelling `ctor` 1.0.13 and `dtor` 0.3.0 emit for `target_vendor = "apple"`: the
    // `__DATA` segment and `__mod_init_func` section dyld scans for initializers, plus the third
    // component LLVM accepts for Mach-O sections. `clang -c` with either this section or the
    // shorter "__DATA,__mod_init_func" puts the pointer in `(__DATA,__mod_init_func)`, so the
    // string is valid; no macOS host was reachable while this was written, so the module itself
    // has not been compiled and only a Darwin run can confirm the hook fires.
    #[link_section = "__DATA,__mod_init_func,mod_init_funcs"]
    static RAISE_ON_START: extern "C" fn() = raise_on_start;

    /// The hook ran: prove the limit this process actually carries, not that a function was
    /// registered. With the hook absent the soft limit stays at launchd's 256 and this fails.
    #[test]
    fn the_test_binary_runs_above_the_launchd_default() {
        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `getrlimit` only writes the struct passed by pointer.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) },
            0,
            "the process reports no descriptor limit"
        );
        let hard = if limits.rlim_max == libc::RLIM_INFINITY {
            u64::MAX
        } else {
            limits.rlim_max
        };
        // What the raise should have produced, from the hard limit this host actually grants.
        // `rlim_cur` is already a `u64` on Darwin; no widening cast is needed here.
        let expected = crate::file_descriptor_limit_target(256, hard);
        assert!(
            limits.rlim_cur >= expected,
            "soft limit {} is below the {} a test run needs; the start-of-process raise did not run",
            limits.rlim_cur,
            expected
        );
    }
}

#[cfg(test)]
mod file_descriptor_limit_tests {
    use super::{file_descriptor_limit_target, FILE_DESCRIPTOR_LIMIT_CAP};

    #[test]
    fn launchd_default_is_raised_to_the_cap() {
        // macOS gives GUI-spawned processes a soft limit of 256 with an infinite hard limit;
        // that is the value a daemon inherits when the app is launched from Finder.
        assert_eq!(
            file_descriptor_limit_target(256, u64::MAX),
            FILE_DESCRIPTOR_LIMIT_CAP
        );
    }

    #[test]
    fn a_generous_limit_is_left_alone() {
        // A shell-launched run already has a high limit; never lower it.
        assert_eq!(file_descriptor_limit_target(1_048_576, u64::MAX), 1_048_576);
        assert_eq!(
            file_descriptor_limit_target(FILE_DESCRIPTOR_LIMIT_CAP, u64::MAX),
            FILE_DESCRIPTOR_LIMIT_CAP
        );
    }

    #[test]
    fn a_finite_hard_limit_bounds_the_target() {
        // Some hosts cap the hard limit; never ask for more than the kernel will grant.
        assert_eq!(file_descriptor_limit_target(256, 4096), 4096);
        assert_eq!(file_descriptor_limit_target(8192, 4096), 8192);
    }

    #[test]
    fn scroll_render_coalescer_coalesces_per_session_until_cleared() {
        let coalescer = super::ScrollRenderCoalescer::default();
        let flag_a = coalescer
            .try_schedule("session-a")
            .expect("first schedule for session-a must succeed");
        assert!(
            coalescer.try_schedule("session-a").is_none(),
            "second schedule while pending must coalesce"
        );
        let flag_b = coalescer
            .try_schedule("session-b")
            .expect("different session schedules independently");

        flag_a.store(false, std::sync::atomic::Ordering::Release);
        assert!(
            coalescer.try_schedule("session-a").is_some(),
            "cleared session must accept a new schedule"
        );
        assert!(coalescer.try_schedule("session-b").is_none());
        flag_b.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Main-window chrome the frontend menu table is attached to: the global app menu bar on macOS
/// and the window menu bar on Windows. Linux gets no menu bar: GTK packs it into the window's
/// default vbox ahead of the webview, which breaks the browser overlay (it wraps the vbox's first
/// child) and offsets X11/Wayland native terminal child surfaces by the bar's height. There the
/// same `SHORTCUTS` table is reachable through the command palette and the shortcuts help dialog.
#[cfg(all(feature = "desktop", not(target_os = "linux")))]
#[cfg(target_os = "macos")]
const APP_MENU_PLATFORM: browser::bridge::menu_table::MenuPlatform =
    browser::bridge::menu_table::MenuPlatform::Macos;
#[cfg(all(feature = "desktop", not(target_os = "linux")))]
#[cfg(not(target_os = "macos"))]
const APP_MENU_PLATFORM: browser::bridge::menu_table::MenuPlatform =
    browser::bridge::menu_table::MenuPlatform::Windows;

/// The last menu table the frontend pushed (`cmd_menu_set_table`), so an identical push does not
/// rebuild the menu.
#[cfg(all(feature = "desktop", not(target_os = "linux")))]
#[derive(Default)]
struct AppMenuTable(parking_lot::Mutex<Option<Vec<browser::bridge::menu_table::MenuSectionSpec>>>);

/// A bare Control+letter belongs to the terminal (readline, signals); a native accelerator would
/// take it before the webview's `shouldYieldControlLetterToTerminal` check could hand it back.
#[cfg(any(all(feature = "desktop", target_os = "macos"), test))]
fn accelerator_claims_terminal_control_letter(accelerator: &str) -> bool {
    let parts: Vec<&str> = accelerator.split('+').collect();
    let Some((key, modifiers)) = parts.split_last() else {
        return false;
    };
    modifiers == ["Ctrl"] && key.len() == 1 && key.chars().all(|ch| ch.is_ascii_alphabetic())
}

/// One menu entry for a registry command. Clicks reach the frontend only through
/// `ipc::native_menu::register_menu_event_forwarder` (`ferryx://menu-action`), so a command has
/// exactly one native dispatch path; the frontend dispatcher drops the matching webview keydown.
#[cfg(all(feature = "desktop", not(target_os = "linux")))]
fn table_menu_item<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    sections: &[browser::bridge::menu_table::MenuSectionSpec],
    item: &browser::bridge::menu_table::MenuItemSpec,
) -> tauri::Result<tauri::menu::MenuItem<R>> {
    let accelerator =
        browser::bridge::menu_table::menu_accelerator(sections, &item.id, APP_MENU_PLATFORM);
    // Windows: the chord is shown, not registered. A registered accelerator is translated in the
    // message loop before WebView2 sees the key, so Ctrl+letter would never reach the terminal.
    #[cfg(not(target_os = "macos"))]
    let label = match &accelerator {
        Some(accelerator) => format!("{}\t{}", item.label, accelerator),
        None => item.label.clone(),
    };
    #[cfg(target_os = "macos")]
    let label = item.label.clone();
    let menu_item =
        tauri::menu::MenuItem::with_id(app, item.id.as_str(), &label, item.enabled, None::<&str>)?;
    #[cfg(target_os = "macos")]
    if let Some(accelerator) =
        accelerator.filter(|accelerator| !accelerator_claims_terminal_control_letter(accelerator))
    {
        // An accelerator the platform cannot parse costs only that chord, never the menu.
        if let Err(error) = menu_item.set_accelerator(Some(accelerator.as_str())) {
            tracing::warn!(id = %item.id, %accelerator, ?error, "Menu accelerator rejected");
        }
    }
    Ok(menu_item)
}

#[cfg(all(feature = "desktop", not(target_os = "linux")))]
fn app_menu_section<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    label: &str,
    items: &[tauri::menu::MenuItem<R>],
) -> tauri::Result<Option<tauri::menu::Submenu<R>>> {
    use tauri::menu::{MenuItemBuilder, SubmenuBuilder};

    let mut builder = SubmenuBuilder::new(app, label);
    let mut has_entries = false;
    // Edit actions in a WKWebView need the predefined items; Windows' webview handles them.
    #[cfg(target_os = "macos")]
    if label == "Edit" {
        builder = builder
            .undo()
            .redo()
            .separator()
            .cut()
            .copy()
            .paste()
            .select_all();
        has_entries = true;
    }
    #[cfg(target_os = "macos")]
    if label == "Window" {
        builder = builder
            .minimize()
            .item(&tauri::menu::PredefinedMenuItem::maximize(app, None)?);
        has_entries = true;
    }
    if has_entries && !items.is_empty() {
        builder = builder.separator();
    }
    for item in items {
        builder = builder.item(item);
        has_entries = true;
    }
    #[cfg(target_os = "macos")]
    if label == "View" {
        if has_entries {
            builder = builder.separator();
        }
        builder = builder.fullscreen();
        has_entries = true;
    }
    if label == "Window" {
        // "Close Window" has no registry action, so it keeps a fixed id handled in Rust.
        let close_window = MenuItemBuilder::with_id("window.close", "Close Window");
        #[cfg(target_os = "macos")]
        let close_window = close_window.accelerator("CmdOrCtrl+Shift+W");
        if has_entries {
            builder = builder.separator();
        }
        builder = builder.item(&close_window.build(app)?);
        has_entries = true;
    }
    if !has_entries {
        return Ok(None);
    }
    builder.build().map(Some)
}

/// Builds the menu bar from the frontend's `SHORTCUTS` table (`buildNativeMenuTable`). Setup
/// installs it with an empty table, so the predefined Edit/View/Window entries exist before the
/// first push.
#[cfg(all(feature = "desktop", not(target_os = "linux")))]
fn install_app_menu<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    sections: &[browser::bridge::menu_table::MenuSectionSpec],
) -> tauri::Result<()> {
    let menu = tauri::menu::Menu::new(app)?;
    #[cfg(target_os = "macos")]
    menu.append(
        &tauri::menu::SubmenuBuilder::new(app, "Ferryx")
            .about(Some(tauri::menu::AboutMetadata {
                name: Some("Ferryx".to_string()),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
                ..Default::default()
            }))
            .separator()
            .services()
            .separator()
            .hide()
            .item(&hide_others_menu_item(app)?)
            .show_all()
            .separator()
            .quit()
            .build()?,
    )?;
    let mut labels: Vec<&str> = sections
        .iter()
        .map(|section| section.label.as_str())
        .collect();
    for required in ["Edit", "View", "Window"] {
        if !labels.contains(&required) {
            let before_help = labels
                .iter()
                .position(|label| *label == "Help")
                .unwrap_or(labels.len());
            labels.insert(before_help, required);
        }
    }
    for label in labels {
        let items = sections
            .iter()
            .filter(|section| section.label == label)
            .flat_map(|section| &section.items)
            .map(|item| table_menu_item(app, sections, item))
            .collect::<tauri::Result<Vec<_>>>()?;
        if let Some(submenu) = app_menu_section(app, label, &items)? {
            menu.append(&submenu)?;
        }
    }
    app.set_menu(menu)?;
    Ok(())
}

/// The application menu's "Hide Others". AppKit's predefined item hides every other application,
/// and on macOS each Chromium browser engine is one, so it hid every engine page view along with
/// them; this one keeps the engines ([`browser::cef_engine::hide_other_applications`]).
#[cfg(all(feature = "desktop", target_os = "macos"))]
fn hide_others_menu_item<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> tauri::Result<tauri::menu::MenuItem<R>> {
    tauri::menu::MenuItemBuilder::with_id(HIDE_OTHERS_MENU_ID, "Hide Others")
        .accelerator("Cmd+Alt+H")
        .build(app)
}

#[cfg(all(feature = "desktop", target_os = "macos"))]
const HIDE_OTHERS_MENU_ID: &str = "app.hideOthers";

/// Handles the Rust-owned menu ids; every other click is forwarded to the frontend by
/// `ipc::native_menu::register_menu_event_forwarder`. Registered once: menu rebuilds keep ids.
#[cfg(all(feature = "desktop", not(target_os = "linux")))]
fn install_app_menu_event_handler<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    // TEMPORARY-DIAGNOSTIC: same opt-in as switchDebug's native sink.
    let shortcut_debug = crate::ipc::debug::switch_debug_sink_enabled(
        cfg!(debug_assertions),
        std::env::var("FERRYX_SWITCH_DEBUG").ok().as_deref(),
    );
    app.on_menu_event(move |app, event| {
        let event_id = event.id().as_ref();
        if shortcut_debug {
            let wall_time_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            tracing::info!(
                event = "shortcut.native.menu",
                action = event_id,
                pid = std::process::id(),
                wall_time_ms,
                "TEMPORARY-DIAGNOSTIC before menu dispatch"
            );
        }
        #[cfg(target_os = "macos")]
        if event_id == HIDE_OTHERS_MENU_ID {
            browser::cef_engine::hide_other_applications();
            return;
        }
        if event_id == "window.close" {
            if let Some(window) = window_registry::focused_window(app) {
                // A remote desktop pane capturing shortcuts sends Cmd+W to the remote host, so the
                // menu accelerator must not close the local window under it.
                #[cfg(feature = "remote-desktop")]
                if app
                    .try_state::<crate::ipc::remote_desktop::RemoteDesktopState>()
                    .is_some_and(|rd_state| rd_state.is_window_capturing(window.label()))
                {
                    return;
                }
                let _ = window.close();
            }
        }
    });
}

#[cfg(feature = "desktop")]
/// Replaces the menu bar with the frontend's `SHORTCUTS` table: labels, enablement and the
/// user's resolved bindings. A push identical to the installed table is a no-op.
#[tauri::command]
fn cmd_menu_set_table<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    sections: Vec<browser::bridge::menu_table::MenuSectionSpec>,
) -> Result<(), ipc::IpcError> {
    #[cfg(not(target_os = "linux"))]
    {
        let table = app.state::<AppMenuTable>();
        let mut installed = table.0.lock();
        if installed.as_deref() == Some(sections.as_slice()) {
            return Ok(());
        }
        install_app_menu(&app, &sections).map_err(|error| {
            ipc::IpcError::new(
                ipc::IpcErrorCode::InternalError,
                format!("menu rebuild failed: {error}"),
            )
        })?;
        *installed = Some(sections);
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let _ = (app, sections);
        Ok(())
    }
}

#[cfg(feature = "desktop")]
/// Pushes the user's shortcut overrides (sparse, keyed by TS action id; `null` unbinds) to
/// the native key sources: the macOS key monitor and the guest browser key sources on all
/// platforms. Menu accelerators follow `cmd_menu_set_table`, whose table already carries the
/// resolved bindings. An empty table restores the built-in defaults.
#[tauri::command]
fn cmd_shortcuts_set_native_table(table: Option<browser::bridge::keys::NativeOverrides>) {
    browser::bridge::keys::set_native_overrides(table);
    // Chromium engine tabs claim their pane shortcuts before the page sees them.
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    browser::cef_engine::push_accelerators();
}

/// Why the main window is being shown. Startup reasons reveal at most once; an explicit user
/// action (a notification click) always shows the window.
#[cfg(feature = "desktop")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainWindowRevealReason {
    /// The frontend painted meaningful content (`cmd_window_reveal`).
    FirstPaint,
    /// [`MAIN_WINDOW_REVEAL_DEADLINE`] passed without a first paint.
    Deadline,
    NotificationActivation,
}

#[cfg(feature = "desktop")]
impl MainWindowRevealReason {
    fn is_startup(self) -> bool {
        matches!(self, Self::FirstPaint | Self::Deadline)
    }
}

/// The main window starts hidden (`"visible": false`) and is shown on first meaningful paint;
/// this deadline shows it anyway, so a stalled or failed frontend never leaves an invisible app.
#[cfg(feature = "desktop")]
pub const MAIN_WINDOW_REVEAL_DEADLINE: std::time::Duration =
    std::time::Duration::from_millis(1_200);

/// Shows, unminimizes and focuses the main window. Returns whether it was shown.
///
/// Every path shares the tray's reveal latch (`tray::mark_main_window_revealed`): a startup
/// reason after any earlier reveal (first paint, deadline, tray, summon hotkey) is a no-op, so the
/// window is shown by startup exactly once and never re-shown over a user's hide. The window is
/// looked up as a `Window`, not a `WebviewWindow`, because browser panes add child webviews to
/// it; showing it never touches those children or the native terminal surfaces.
#[cfg(feature = "desktop")]
pub fn reveal_main_window<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    reason: MainWindowRevealReason,
) -> bool {
    let Some(window) = app.get_window(window_registry::PRIMARY_WINDOW_LABEL) else {
        return false;
    };
    let first = crate::tray::mark_main_window_revealed(app);
    if reason.is_startup() && !first {
        return false;
    }
    tracing::info!(?reason, first, "Revealing main window");
    if window.is_minimized().unwrap_or(false) {
        if let Err(error) = window.unminimize() {
            tracing::warn!(?reason, "failed to unminimize main window: {error}");
        }
    }
    if let Err(error) = window.show() {
        tracing::warn!(?reason, "failed to show main window: {error}");
    }
    if let Err(error) = window.set_focus() {
        tracing::warn!(?reason, "failed to focus main window: {error}");
    }
    true
}

#[cfg(feature = "desktop")]
/// Called once the frontend painted meaningful content. Only the primary window starts hidden,
/// so a call from a secondary window is a no-op. Synchronous, so it runs on the main thread.
#[tauri::command]
fn cmd_window_reveal<R: tauri::Runtime>(window: tauri::Window<R>) -> bool {
    if window.label() != window_registry::PRIMARY_WINDOW_LABEL {
        return false;
    }
    reveal_main_window(window.app_handle(), MainWindowRevealReason::FirstPaint)
}

/// Shows the main window at [`MAIN_WINDOW_REVEAL_DEADLINE`] unless a paint revealed it first.
#[cfg(feature = "desktop")]
fn spawn_main_window_reveal_deadline<R: tauri::Runtime>(app: tauri::AppHandle<R>) {
    tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
        tokio::time::sleep(MAIN_WINDOW_REVEAL_DEADLINE).await;
        let handle = app.clone();
        if let Err(error) = app.run_on_main_thread(move || {
            reveal_main_window(&handle, MainWindowRevealReason::Deadline);
        }) {
            tracing::error!("main window reveal deadline could not reach the main thread: {error}");
        }
    }));
}

/// The chords one AppKit key event can stand for, in the legacy predicates' terms: the
/// physical key (keyCode), plus the typed character for Cmd+W and the 1..9 digits, which the
/// legacy predicates also matched by character. A typed digit wins over the keyCode digit.
#[cfg(target_os = "macos")]
fn macos_monitor_chords(
    flags: objc2_app_kit::NSEventModifierFlags,
    characters: Option<&str>,
    key_code: u16,
) -> Vec<browser::bridge::keys::Chord> {
    use browser::bridge::keys::{mac_key_id, Chord, KeyId};
    use objc2_app_kit::NSEventModifierFlags as Flags;
    let chord = |key| Chord {
        key,
        ctrl: flags.contains(Flags::Control),
        meta: flags.contains(Flags::Command),
        alt: flags.contains(Flags::Option),
        shift: flags.contains(Flags::Shift),
    };
    let typed = if is_unshifted_cmd_w_characters(characters) {
        Some(KeyId::Letter('w'))
    } else {
        characters
            .and_then(|chars| chars.chars().next())
            .and_then(|char| char.to_digit(10))
            .filter(|digit| (1..=9).contains(digit))
            .map(|digit| KeyId::Digit(digit as u8))
    };
    let physical = mac_key_id(key_code);
    let mut chords = Vec::with_capacity(2);
    if let Some(key) = typed {
        chords.push(chord(key));
    }
    if !(matches!(typed, Some(KeyId::Digit(_))) && matches!(physical, KeyId::Digit(_))) {
        chords.push(chord(physical));
    }
    chords
}

#[cfg(target_os = "macos")]
pub fn is_unshifted_cmd_w_modifiers(flags: objc2_app_kit::NSEventModifierFlags) -> bool {
    use objc2_app_kit::NSEventModifierFlags;
    flags.contains(NSEventModifierFlags::Command)
        && !flags.contains(NSEventModifierFlags::Shift)
        && !flags.contains(NSEventModifierFlags::Control)
        && !flags.contains(NSEventModifierFlags::Option)
}

#[cfg(target_os = "macos")]
pub fn is_unshifted_cmd_w_characters(characters: Option<&str>) -> bool {
    characters.is_some_and(|chars| chars.eq_ignore_ascii_case("w"))
}

#[cfg(target_os = "macos")]
pub const ANSI_KEY_CODE_C: u16 = 8;

#[cfg(target_os = "macos")]
pub const ANSI_KEY_CODE_W: u16 = 13;

#[cfg(target_os = "macos")]
pub const ANSI_KEY_CODE_V: u16 = 9;

#[cfg(target_os = "macos")]
pub const ANSI_KEY_CODE_T: u16 = 17;

#[cfg(target_os = "macos")]
pub const ANSI_KEY_CODE_D: u16 = 2;

#[cfg(target_os = "macos")]
pub const ANSI_KEY_CODE_K: u16 = 40;

#[cfg(target_os = "macos")]
pub const ANSI_KEY_CODE_B: u16 = 11;

#[cfg(target_os = "macos")]
pub const ANSI_KEY_CODE_COMMA: u16 = 43;

#[cfg(target_os = "macos")]
pub const ANSI_KEY_CODE_TAB: u16 = 48;

#[cfg(target_os = "macos")]
pub const ANSI_KEY_CODE_RIGHT_BRACKET: u16 = 30;

#[cfg(target_os = "macos")]
pub const ANSI_KEY_CODE_LEFT_BRACKET: u16 = 33;

#[cfg(target_os = "macos")]
pub const NATIVE_TERMINAL_COPY_OR_INTERRUPT_EVENT: &str = "native_terminal_copy_or_interrupt";

#[cfg(target_os = "macos")]
pub const ANSI_KEY_CODE_1: u16 = 18;
#[cfg(target_os = "macos")]
pub const ANSI_KEY_CODE_5: u16 = 23;
#[cfg(target_os = "macos")]
pub const ANSI_KEY_CODE_9: u16 = 25;

/// macOS keyCodes for the top-row digits 1..9, in order.
#[cfg(target_os = "macos")]
const ANSI_DIGIT_KEY_CODES: [u16; 9] = [18, 19, 20, 21, 23, 22, 26, 28, 25];

/// Returns the pressed digit when the event is a Ctrl+1..9 tab selection.
#[cfg(target_os = "macos")]
pub fn ctrl_digit(
    flags: objc2_app_kit::NSEventModifierFlags,
    characters: Option<&str>,
    key_code: u16,
) -> Option<u8> {
    if !flags.contains(objc2_app_kit::NSEventModifierFlags::Control)
        || flags.contains(objc2_app_kit::NSEventModifierFlags::Command)
        || flags.contains(objc2_app_kit::NSEventModifierFlags::Option)
        || flags.contains(objc2_app_kit::NSEventModifierFlags::Shift)
    {
        return None;
    }

    if let Some(digit) = characters
        .and_then(|chars| chars.chars().next())
        .and_then(|char| char.to_digit(10))
    {
        if (1..=9).contains(&digit) {
            return Some(digit as u8);
        }
    }

    ANSI_DIGIT_KEY_CODES
        .iter()
        .position(|candidate| *candidate == key_code)
        .map(|index| index as u8 + 1)
}

/// Returns Some(true) for next tab (Ctrl+Tab), Some(false) for prev tab (Ctrl+Shift+Tab).
#[cfg(target_os = "macos")]
pub fn is_ctrl_tab(flags: objc2_app_kit::NSEventModifierFlags, key_code: u16) -> Option<bool> {
    if !flags.contains(objc2_app_kit::NSEventModifierFlags::Control)
        || flags.contains(objc2_app_kit::NSEventModifierFlags::Command)
        || flags.contains(objc2_app_kit::NSEventModifierFlags::Option)
        || key_code != ANSI_KEY_CODE_TAB
    {
        return None;
    }
    Some(!flags.contains(objc2_app_kit::NSEventModifierFlags::Shift))
}

/// Returns Some(true) for next tab (Cmd+Shift+]), Some(false) for prev tab (Cmd+Shift+[).
#[cfg(target_os = "macos")]
pub fn is_cmd_shift_bracket(
    flags: objc2_app_kit::NSEventModifierFlags,
    key_code: u16,
) -> Option<bool> {
    if !flags.contains(objc2_app_kit::NSEventModifierFlags::Command)
        || !flags.contains(objc2_app_kit::NSEventModifierFlags::Shift)
        || flags.contains(objc2_app_kit::NSEventModifierFlags::Control)
        || flags.contains(objc2_app_kit::NSEventModifierFlags::Option)
    {
        return None;
    }
    if key_code == ANSI_KEY_CODE_RIGHT_BRACKET {
        Some(true)
    } else if key_code == ANSI_KEY_CODE_LEFT_BRACKET {
        Some(false)
    } else {
        None
    }
}

/// Returns Some(false) for split right (Cmd+D), Some(true) for split down (Cmd+Shift+D).
#[cfg(target_os = "macos")]
pub fn is_cmd_d_split(flags: objc2_app_kit::NSEventModifierFlags, key_code: u16) -> Option<bool> {
    if !flags.contains(objc2_app_kit::NSEventModifierFlags::Command)
        || flags.contains(objc2_app_kit::NSEventModifierFlags::Control)
        || flags.contains(objc2_app_kit::NSEventModifierFlags::Option)
        || key_code != ANSI_KEY_CODE_D
    {
        return None;
    }
    Some(flags.contains(objc2_app_kit::NSEventModifierFlags::Shift))
}

/// Returns true when flags match an unshifted Command modifier for a specific key code.
#[cfg(target_os = "macos")]
pub fn is_unshifted_cmd_key(
    flags: objc2_app_kit::NSEventModifierFlags,
    key_code: u16,
    target_code: u16,
) -> bool {
    flags.contains(objc2_app_kit::NSEventModifierFlags::Command)
        && !flags.contains(objc2_app_kit::NSEventModifierFlags::Shift)
        && !flags.contains(objc2_app_kit::NSEventModifierFlags::Control)
        && !flags.contains(objc2_app_kit::NSEventModifierFlags::Option)
        && key_code == target_code
}

/// Returns the pressed digit when the event is an unshifted Cmd+1..9.
///
/// The standard macOS Window menu owns Cmd+digit, so AppKit consumes those
/// events and the webview never receives a `keydown`. The local key monitor uses
/// this to claim them for worktree selection, exactly as it already does for
/// unshifted Cmd+W.
#[cfg(target_os = "macos")]
pub fn unshifted_cmd_digit(
    flags: objc2_app_kit::NSEventModifierFlags,
    characters: Option<&str>,
    key_code: u16,
) -> Option<u8> {
    if !is_unshifted_cmd_w_modifiers(flags) {
        return None;
    }

    if let Some(digit) = characters
        .and_then(|chars| chars.chars().next())
        .and_then(|char| char.to_digit(10))
    {
        if (1..=9).contains(&digit) {
            return Some(digit as u8);
        }
    }

    ANSI_DIGIT_KEY_CODES
        .iter()
        .position(|candidate| *candidate == key_code)
        .map(|index| index as u8 + 1)
}

#[cfg(target_os = "macos")]
pub fn is_unshifted_cmd_w(
    flags: objc2_app_kit::NSEventModifierFlags,
    characters: Option<&str>,
    key_code: u16,
) -> bool {
    is_unshifted_cmd_w_modifiers(flags)
        && (is_unshifted_cmd_w_characters(characters) || key_code == ANSI_KEY_CODE_W)
}

#[cfg(target_os = "macos")]
pub fn is_unshifted_cmd_v(
    flags: objc2_app_kit::NSEventModifierFlags,
    characters: Option<&str>,
    key_code: u16,
) -> bool {
    is_unshifted_cmd_w_modifiers(flags)
        && (characters.is_some_and(|chars| chars.eq_ignore_ascii_case("v"))
            || key_code == ANSI_KEY_CODE_V)
}

#[cfg(target_os = "macos")]
pub fn is_unshifted_cmd_c(
    flags: objc2_app_kit::NSEventModifierFlags,
    characters: Option<&str>,
    key_code: u16,
) -> bool {
    is_unshifted_cmd_w_modifiers(flags)
        && (characters.is_some_and(|chars| chars.eq_ignore_ascii_case("c"))
            || key_code == ANSI_KEY_CODE_C)
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeTerminalPasteAction {
    EmitAndConsume,
    ConsumeOnly,
    PassThrough,
}

#[cfg(target_os = "macos")]
pub const fn native_key_event_has_characters(event_type: objc2_app_kit::NSEventType) -> bool {
    matches!(
        event_type,
        objc2_app_kit::NSEventType::KeyDown | objc2_app_kit::NSEventType::KeyUp
    )
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NativeTerminalPasteLatch {
    latched: bool,
}

#[cfg(target_os = "macos")]
impl NativeTerminalPasteLatch {
    pub const fn new() -> Self {
        Self { latched: false }
    }

    pub fn is_latched(&self) -> bool {
        self.latched
    }

    pub fn handle_event(
        &mut self,
        event_type: objc2_app_kit::NSEventType,
        flags: objc2_app_kit::NSEventModifierFlags,
        characters: Option<&str>,
        key_code: u16,
        has_focused_terminal: bool,
    ) -> NativeTerminalPasteAction {
        match event_type {
            objc2_app_kit::NSEventType::KeyDown => {
                if !has_focused_terminal || !is_unshifted_cmd_v(flags, characters, key_code) {
                    NativeTerminalPasteAction::PassThrough
                } else if self.latched {
                    NativeTerminalPasteAction::ConsumeOnly
                } else {
                    self.latched = true;
                    NativeTerminalPasteAction::EmitAndConsume
                }
            }
            objc2_app_kit::NSEventType::KeyUp => {
                if key_code == ANSI_KEY_CODE_V
                    || characters.is_some_and(|chars| chars.eq_ignore_ascii_case("v"))
                {
                    self.latched = false;
                }
                NativeTerminalPasteAction::PassThrough
            }
            objc2_app_kit::NSEventType::FlagsChanged => {
                if !flags.contains(objc2_app_kit::NSEventModifierFlags::Command) {
                    self.latched = false;
                }
                NativeTerminalPasteAction::PassThrough
            }
            _ => NativeTerminalPasteAction::PassThrough,
        }
    }
}

/// Maps an AppKit chord to an app-chrome browser action through the single table in
/// `browser::bridge::keys`, so the guest key source and the other platforms agree.
#[cfg(target_os = "macos")]
fn macos_guest_chord_action(
    flags: objc2_app_kit::NSEventModifierFlags,
    key_code: u16,
) -> Option<&'static str> {
    use browser::bridge::keys::{chord_to_action, mac_key_id, Chord, KeyPlatform};
    use objc2_app_kit::NSEventModifierFlags as Flags;
    chord_to_action(
        Chord {
            key: mac_key_id(key_code),
            ctrl: flags.contains(Flags::Control),
            meta: flags.contains(Flags::Command),
            alt: flags.contains(Flags::Option),
            shift: flags.contains(Flags::Shift),
        },
        KeyPlatform::Mac,
    )
}

/// Tracks Control across FlagsChanged events: returns the switcher-commit action when this
/// event releases Control (it was down on the previous FlagsChanged and is not now).
#[cfg(target_os = "macos")]
fn macos_control_release(
    control_was_down: &std::cell::Cell<bool>,
    control_down: bool,
) -> Option<&'static str> {
    let released = control_was_down.replace(control_down) && !control_down;
    released.then_some(browser::bridge::keys::CONTROL_RELEASED_ACTION)
}

/// The browser whose guest WKWebView (registered by the platform bridge install) contains
/// the event window's first responder. None when no guest has focus.
#[cfg(target_os = "macos")]
fn macos_focused_browser_guest(
    manager: &browser::BrowserManager,
    event: &objc2_app_kit::NSEvent,
) -> Option<String> {
    use objc2_app_kit::NSView;

    if !manager.has_guest_views() {
        return None;
    }
    let mtm = objc2::MainThreadMarker::new()?;
    let window = event.window(mtm)?;
    let responder = window.firstResponder()?;
    macos_browser_guest_containing(manager, responder.downcast::<NSView>().ok())
}

/// The browser whose guest WKWebView is `view` or one of its ancestors.
#[cfg(target_os = "macos")]
fn macos_browser_guest_containing(
    manager: &browser::BrowserManager,
    view: Option<objc2::rc::Retained<objc2_app_kit::NSView>>,
) -> Option<String> {
    let mut view = view;
    while let Some(current) = view {
        let ptr = objc2::rc::Retained::as_ptr(&current) as usize;
        if let Some(browser_id) = manager.browser_for_guest_view(ptr) {
            return Some(browser_id);
        }
        // SAFETY: the superview is retained by the returned `Retained` for this iteration.
        view = unsafe { current.superview() };
    }
    None
}

#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
fn macos_hit_browser_guest(
    manager: &browser::BrowserManager,
    ns_window: &objc2_app_kit::NSWindow,
    event: &objc2_app_kit::NSEvent,
) -> Option<String> {
    if !manager.has_guest_views() {
        return None;
    }
    let content_view = ns_window.contentView()?;
    // `hitTest:` takes a point in the receiver's superview coordinate space.
    // SAFETY: the superview is retained by the returned `Retained` while it is used here.
    let point = if let Some(superview) = unsafe { content_view.superview() } {
        superview.convertPoint_fromView(event.locationInWindow(), None)
    } else {
        event.locationInWindow()
    };
    macos_browser_guest_containing(manager, content_view.hitTest(point))
}

/// Whether the key window's first responder (WKWebView's content view in a guest) is
/// composing IME text. Probed dynamically through NSTextInputClient's hasMarkedText, so a
/// responder that does not implement it counts as not composing.
#[cfg(target_os = "macos")]
fn macos_first_responder_has_marked_text(event: &objc2_app_kit::NSEvent) -> bool {
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        return false;
    };
    let Some(responder) = event.window(mtm).and_then(|window| window.firstResponder()) else {
        return false;
    };
    let responder: &objc2::runtime::AnyObject = &responder;
    if !responder.class().responds_to(objc2::sel!(hasMarkedText)) {
        return false;
    }
    // SAFETY: the selector exists on this class (checked above) and NSTextInputClient
    // declares it as - (BOOL)hasMarkedText; called on the main thread.
    let composing: bool = unsafe { objc2::msg_send![responder, hasMarkedText] };
    composing
}

#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
static MACOS_WINDOW_NUMBER_CACHE: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<isize, String>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
fn macos_window_number<R: tauri::Runtime>(window: &tauri::Window<R>) -> Option<isize> {
    use objc2_app_kit::NSWindow;
    let raw_window = window.ns_window().ok()?;
    if raw_window.is_null() {
        return None;
    }
    // SAFETY: Tauri returns a live NSWindow pointer; monitors run on the main thread.
    let ns_window = unsafe { &*(raw_window as *const NSWindow) };
    Some(ns_window.windowNumber())
}

#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
fn evict_macos_window_number_cache(label: &str) {
    MACOS_WINDOW_NUMBER_CACHE
        .lock()
        .retain(|_, cached_label| cached_label != label);
}

/// The app window (`main` or `ws-*`) whose NSWindow has `window_number`, if any.
#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
fn macos_app_window_by_number<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    window_number: isize,
) -> Option<tauri::Window<R>> {
    if window_number == 0 {
        return None;
    }
    // Fast path: resolve cached label directly via `get_window` without cloning the full
    // `app.windows()` map on every scroll/click/key tick, then verify the live `windowNumber`
    // so closed or recycled NSWindow numbers can never return a stale window.
    if let Some(label) = MACOS_WINDOW_NUMBER_CACHE
        .lock()
        .get(&window_number)
        .cloned()
    {
        if let Some(window) = app.get_window(&label) {
            if macos_window_number(&window) == Some(window_number) {
                return Some(window);
            }
        }
    }
    let mut refreshed = Vec::new();
    let mut matched = None;
    for (label, window) in app.windows() {
        if !window_registry::is_app_window_label(&label) {
            continue;
        }
        if let Some(num) = macos_window_number(&window) {
            refreshed.push((num, label));
            if num == window_number {
                matched = Some(window);
            }
        }
    }
    let mut cache = MACOS_WINDOW_NUMBER_CACHE.lock();
    cache.clear();
    cache.extend(refreshed);
    matched
}

/// The app window an NSEvent was delivered to, else the focused app window (an event without a
/// window, such as a key event while a panel is key, still targets the window the user works in).
#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
fn macos_event_app_window<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    event: &objc2_app_kit::NSEvent,
) -> Option<tauri::Window<R>> {
    macos_app_window_by_number(app, event.windowNumber())
        .or_else(|| window_registry::focused_window(app))
}

/// The attached session under a point of `window`'s content view, restricted to the sessions that
/// window owns: surfaces of other windows share the same logical coordinate space.
#[cfg(all(target_os = "macos", feature = "native-terminal"))]
fn macos_window_session_at<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    surface_host: &NativeTerminalSurfaceHostState,
    window: &tauri::Window<R>,
    logical_x: f64,
    logical_y: f64,
) -> Option<String> {
    let label = window.label();
    surface_host.session_at_logical_point_matching(logical_x, logical_y, |session_id| {
        window_registry::window_for_session(app, session_id)
            .is_some_and(|owner| owner.label() == label)
    })
}

#[cfg(all(feature = "desktop", feature = "remote-desktop", target_os = "macos"))]
fn macos_flags_to_rd_modifiers(flags: objc2_app_kit::NSEventModifierFlags) -> u16 {
    use objc2_app_kit::NSEventModifierFlags as Flags;
    let mut bits: u16 = 0;
    if flags.contains(Flags::Shift) {
        bits |= 1 << 0;
    }
    if flags.contains(Flags::Control) {
        bits |= 1 << 1;
    }
    if flags.contains(Flags::Option) {
        bits |= 1 << 2;
    }
    if flags.contains(Flags::Command) {
        bits |= 1 << 3;
    }
    if flags.contains(Flags::CapsLock) {
        bits |= 1 << 4;
    }
    bits
}

/// The palette chord toggles, so a held key must act once; every other chord may repeat.
#[cfg(any(all(target_os = "macos", feature = "desktop"), test))]
fn macos_drops_repeat(action: &str, repeated: bool) -> bool {
    repeated && action == "menu_command_palette"
}

#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
fn install_macos_key_monitor<R: tauri::Runtime>(app: &tauri::App<R>) -> tauri::Result<()> {
    use block2::RcBlock;
    use objc2_app_kit::{NSEvent, NSEventMask, NSEventModifierFlags, NSEventType};
    use std::cell::Cell;
    use std::ptr::{self, NonNull};

    let app_handle = app.handle().clone();
    let browser_manager = app.state::<Arc<browser::BrowserManager>>().inner().clone();
    #[cfg(feature = "remote-desktop")]
    let rd_state = app
        .state::<ipc::remote_desktop::RemoteDesktopState>()
        .inner()
        .clone();
    #[cfg(feature = "remote-desktop")]
    let captured_rd_keys = std::cell::RefCell::new(std::collections::HashSet::<u16>::new());
    #[cfg(feature = "remote-desktop")]
    let rd_prev_mods = Cell::new(0u16);
    #[cfg(feature = "remote-desktop")]
    let rd_used_mods = Cell::new(0u16);
    #[cfg(feature = "native-terminal")]
    let surface_host = app
        .state::<NativeTerminalSurfaceHostState>()
        .inner()
        .clone();
    let paste_latch = Cell::new(NativeTerminalPasteLatch::new());
    let control_was_down = Cell::new(false);
    let last_key_guest: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
    // TEMPORARY-DIAGNOSTIC: opt-in outside callback; no added locks or file I/O.
    let shortcut_debug = crate::ipc::debug::switch_debug_sink_enabled(
        cfg!(debug_assertions),
        std::env::var("FERRYX_SWITCH_DEBUG").ok().as_deref(),
    );
    let trace_pid = std::process::id();
    let block = RcBlock::new(move |event_ptr: NonNull<NSEvent>| -> *mut NSEvent {
        let event = unsafe { event_ptr.as_ref() };
        let event_type = event.r#type();
        let flags = event.modifierFlags();
        let key_code = event.keyCode();

        // Remote desktop shortcut capture intercepts Command/Control/Option chords (and
        // fullscreen special keys) before AppKit menus, Ferryx monitor_action, and native
        // terminal copy/paste handlers.
        #[cfg(feature = "remote-desktop")]
        {
            use crate::ipc::remote_desktop::RdCaptureMode;
            use crate::rd_input_capture::{
                should_capture_macos_local_key, KEY_ALT_LEFT, KEY_CTRL_LEFT, KEY_META_LEFT,
                KEY_SHIFT_LEFT, MOD_ALT, MOD_CTRL, MOD_META, MOD_SHIFT,
            };

            let capturing_window = macos_app_window_by_number(&app_handle, event.windowNumber())
                .and_then(|window| {
                    let mode = rd_state.capture_mode_for_window(window.label());
                    (mode != RdCaptureMode::Off).then_some((window, mode))
                });
            if let Some((window, capture_mode)) = capturing_window {
                let label = window.label();
                let mod_bits = macos_flags_to_rd_modifiers(flags);
                match event_type {
                    NSEventType::FlagsChanged => {
                        let prev_mods = rd_prev_mods.get();
                        rd_prev_mods.set(mod_bits);
                        let released_mask =
                            (prev_mods & !mod_bits) & (MOD_META | MOD_CTRL | MOD_ALT | MOD_SHIFT);
                        // macOS omits KeyUp for keys pressed under Command; release stuck keys
                        // with `prev_mods` FIRST so KeyUp precedes FlagsChanged(mod up), then
                        // drop any modifier used by a captured chord so InputMapper never sticks.
                        if released_mask != 0 {
                            let stuck: Vec<u16> = captured_rd_keys.borrow_mut().drain().collect();
                            if !stuck.is_empty() {
                                rd_state.release_captured_keys(label, &stuck, prev_mods);
                            }
                            let mut used = rd_used_mods.get();
                            for (bit, key) in [
                                (MOD_META, KEY_META_LEFT),
                                (MOD_CTRL, KEY_CTRL_LEFT),
                                (MOD_ALT, KEY_ALT_LEFT),
                                (MOD_SHIFT, KEY_SHIFT_LEFT),
                            ] {
                                if (released_mask & bit != 0) && (used & bit != 0) {
                                    used &= !bit;
                                    let _ =
                                        rd_state.handle_captured_key(label, key, false, mod_bits);
                                }
                            }
                            rd_used_mods.set(used);
                        }
                        return event_ptr.as_ptr();
                    }
                    NSEventType::KeyUp => {
                        if captured_rd_keys.borrow_mut().remove(&key_code) {
                            let _ = rd_state.handle_captured_key(label, key_code, false, mod_bits);
                            return ptr::null_mut();
                        }
                        return event_ptr.as_ptr();
                    }
                    NSEventType::KeyDown => {
                        rd_prev_mods.set(mod_bits);
                        let has_marked = macos_first_responder_has_marked_text(event);
                        if should_capture_macos_local_key(
                            capture_mode,
                            key_code,
                            mod_bits,
                            has_marked,
                        ) {
                            if has_marked {
                                crate::rd_input_capture::macos::unmark_first_responder_text(event);
                            }
                            if rd_state.handle_captured_key(label, key_code, true, mod_bits) {
                                captured_rd_keys.borrow_mut().insert(key_code);
                                rd_used_mods.set(
                                    rd_used_mods.get()
                                        | (mod_bits & (MOD_META | MOD_CTRL | MOD_ALT | MOD_SHIFT)),
                                );
                                return ptr::null_mut();
                            }
                            return event_ptr.as_ptr();
                        }
                        // Plain typing, unmodified IME composition, and local escape hatches
                        // (`Ctrl+Shift+Alt+S` / fullscreen `Ctrl+Shift+Alt+F`) go straight to
                        // WKWebView, bypassing Ferryx monitor_action and terminal steals.
                        return event_ptr.as_ptr();
                    }
                    _ => return event_ptr.as_ptr(),
                }
            } else if !captured_rd_keys.borrow().is_empty() || rd_used_mods.get() != 0 {
                captured_rd_keys.borrow_mut().clear();
                rd_prev_mods.set(0);
                rd_used_mods.set(0);
            }
        }

        let trace_chord = shortcut_debug
            && event_type == NSEventType::KeyDown
            && flags.intersects(
                objc2_app_kit::NSEventModifierFlags::Command
                    | objc2_app_kit::NSEventModifierFlags::Control
                    | objc2_app_kit::NSEventModifierFlags::Option,
            );
        if trace_chord {
            let wall_time_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            tracing::info!(
                event = "shortcut.native.keydown",
                pid = trace_pid,
                wall_time_ms,
                key_code = event.keyCode(),
                modifier_flags = flags.bits(),
                platform = "macos",
                "TEMPORARY-DIAGNOSTIC before routing/focus lock"
            );
        }
        let chars = if native_key_event_has_characters(event_type) {
            event.charactersIgnoringModifiers()
        } else {
            None
        };
        let chars_str = chars.as_deref().map(|s| s.to_string());
        // Releasing Control while a guest owns focus commits the Maho tab switcher: the app
        // webview's DOM keyup never fires then. The event still goes on to WebKit.
        if event_type == NSEventType::FlagsChanged {
            let control_down = flags.contains(objc2_app_kit::NSEventModifierFlags::Control);
            if let Some(action) = macos_control_release(&control_was_down, control_down) {
                if let Some(browser_id) = macos_focused_browser_guest(&browser_manager, event) {
                    let _ = app_handle.emit(
                        browser::BROWSER_SHORTCUT_REQUESTED_EVENT,
                        browser::BrowserShortcutRequestedPayload {
                            browser_id,
                            action: action.to_string(),
                        },
                    );
                }
            }
        }
        // Guest-focused chords come from this native source, which page script cannot
        // synthesize (design 4.2). The main window keeps the menu_* routing below.
        if event_type == NSEventType::KeyDown {
            let focused_guest = macos_focused_browser_guest(&browser_manager, event);
            *last_key_guest.borrow_mut() = focused_guest.clone();
            if let Some(browser_id) = focused_guest {
                // IME composition in the guest: the key belongs to the input method, so hand
                // the event to WebKit untouched (no chord, no menu routing).
                if macos_first_responder_has_marked_text(event) {
                    return event_ptr.as_ptr();
                }
                if let Some(action) = macos_guest_chord_action(flags, key_code) {
                    if trace_chord {
                        tracing::info!(
                            event = "shortcut.native.forward",
                            action,
                            browser_id = %browser_id,
                            "TEMPORARY-DIAGNOSTIC"
                        );
                    }
                    let _ = app_handle.emit(
                        browser::BROWSER_SHORTCUT_REQUESTED_EVENT,
                        browser::BrowserShortcutRequestedPayload {
                            browser_id,
                            action: action.to_string(),
                        },
                    );
                    return ptr::null_mut();
                }
            }
        } else if event_type == NSEventType::KeyUp {
            // Detect keyboard focus transitions (e.g. Tab from DOM into WKWebView or out) while
            // never re-emitting on key release inside an already-focused guest or after a chord.
            let current_guest = macos_focused_browser_guest(&browser_manager, event);
            let changed = *last_key_guest.borrow() != current_guest;
            if changed {
                *last_key_guest.borrow_mut() = current_guest.clone();
                if let Some(window) = macos_event_app_window(&app_handle, event) {
                    match current_guest {
                        Some(browser_id) => {
                            crate::ipc::browser::note_user_page_focused(
                                &app_handle,
                                &browser_manager,
                                Some(window.label()),
                                &browser_id,
                            );
                        }
                        None => {
                            browser_manager.clear_user_page_focus(Some(window.label()));
                        }
                    }
                }
            }
        }
        let monitor_hit = if event_type == NSEventType::KeyDown {
            browser::bridge::keys::monitor_action(&macos_monitor_chords(
                flags,
                chars_str.as_deref(),
                key_code,
            ))
        } else {
            None
        };

        if let Some((action, digit)) = monitor_hit {
            if macos_drops_repeat(action, event.isARepeat()) {
                return ptr::null_mut();
            }
            if trace_chord {
                tracing::info!(
                    event = "shortcut.native.forward",
                    action,
                    digit = ?digit,
                    "TEMPORARY-DIAGNOSTIC"
                );
            }
            let delivered = match digit {
                Some(digit) => shortcut_dispatch::dispatch(&app_handle, action, digit),
                None => shortcut_dispatch::dispatch(&app_handle, action, ()),
            };
            if delivered {
                ptr::null_mut()
            } else {
                event_ptr.as_ptr()
            }
        } else {
            if trace_chord {
                tracing::info!(
                    event = "shortcut.native.focus.start",
                    "TEMPORARY-DIAGNOSTIC"
                );
            }
            let has_focused_terminal = {
                #[cfg(feature = "native-terminal")]
                {
                    surface_host.has_focused_session()
                }
                #[cfg(not(feature = "native-terminal"))]
                {
                    false
                }
            };
            if trace_chord {
                tracing::info!(
                    event = "shortcut.native.focus.return",
                    has_focused_terminal,
                    "TEMPORARY-DIAGNOSTIC"
                );
            }
            if event_type == NSEventType::KeyDown
                && is_unshifted_cmd_c(flags, chars_str.as_deref(), key_code)
            {
                if trace_chord {
                    tracing::info!(
                        event = "shortcut.native.copy",
                        has_focused_terminal,
                        key_code,
                        "TEMPORARY-DIAGNOSTIC"
                    );
                }
                if has_focused_terminal {
                    if let Some(window) = macos_event_app_window(&app_handle, event) {
                        let _ = app_handle.emit_to(
                            window.label(),
                            NATIVE_TERMINAL_COPY_OR_INTERRUPT_EVENT,
                            (),
                        );
                    }
                    ptr::null_mut()
                } else {
                    event_ptr.as_ptr()
                }
            } else {
                let mut latch = paste_latch.get();
                let action = latch.handle_event(
                    event_type,
                    flags,
                    chars_str.as_deref(),
                    key_code,
                    has_focused_terminal,
                );
                paste_latch.set(latch);
                if trace_chord {
                    tracing::info!(
                        event = "shortcut.native.paste",
                        ?action,
                        has_focused_terminal,
                        key_code,
                        "TEMPORARY-DIAGNOSTIC"
                    );
                }
                match action {
                    NativeTerminalPasteAction::EmitAndConsume => {
                        if let Some(window) = macos_event_app_window(&app_handle, event) {
                            let _ = app_handle.emit_to(window.label(), "native_terminal_paste", ());
                        }
                        ptr::null_mut()
                    }
                    NativeTerminalPasteAction::ConsumeOnly => ptr::null_mut(),
                    NativeTerminalPasteAction::PassThrough => event_ptr.as_ptr(),
                }
            }
        }
    });

    let monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(
            NSEventMask::KeyDown | NSEventMask::KeyUp | NSEventMask::FlagsChanged,
            &block,
        )
    };
    if let Some(monitor) = monitor {
        std::mem::forget(monitor);
    }

    Ok(())
}

/// Per-window setup every app window (`main` at setup, `ws-*` on creation) needs: on macOS the
/// themed window backing, the webview as first responder, the window-level drag registration
/// released and the Finder file drop destination installed; on every platform initial focus.
/// Must run on the main thread.
#[cfg(feature = "desktop")]
pub(crate) fn configure_app_window<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
) -> tauri::Result<()> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(raw_window) = window.ns_window() {
            if !raw_window.is_null() {
                // SAFETY: Tauri returns a live NSWindow pointer; this runs on the main thread.
                let native_window = unsafe { &*(raw_window as *const objc2_app_kit::NSWindow) };
                #[cfg(feature = "native-terminal")]
                crate::native_terminal::platform::macos::configure_window_background(
                    native_window,
                    crate::native_terminal::renderer::RendererTheme::default().background,
                );
                if let Ok(raw_webview) = window.ns_view() {
                    if !raw_webview.is_null() {
                        unsafe {
                            let webview_view = &*(raw_webview as *const objc2_app_kit::NSView);
                            let _ = native_window.makeFirstResponder(Some(webview_view));
                        }
                    }
                }
            }
        }
        let _ = window.set_focus();
        release_macos_window_drag_destination(window)?;
        install_macos_file_drop_destination(window)?;
    }
    #[cfg(target_os = "linux")]
    {
        let _ = window.set_focus();
        crate::browser::bridge::linux::install_app_webview_focus_observer(window);
        if let Err(error) = crate::linux_file_drop::install(window) {
            tracing::warn!("failed to install the Linux file drop destination: {error}");
        }
    }
    #[cfg(target_os = "windows")]
    {
        let _ = window.set_focus();
        crate::browser::bridge::windows::install_app_webview_focus_observer(window);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = window.set_focus();
    }
    #[cfg(feature = "remote-desktop")]
    {
        crate::rd_input_capture::register_window(window);
        if window.is_focused().unwrap_or(false) {
            if let Some(rd_state) =
                window.try_state::<crate::ipc::remote_desktop::RemoteDesktopState>()
            {
                rd_state.note_window_focus(window.label(), true);
            }
        }
    }
    Ok(())
}

#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
fn install_macos_file_drop_destination<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
) -> tauri::Result<()> {
    let raw_window = window.ns_window()?;
    let app_handle = window.app_handle().clone();
    let label = window.label().to_string();

    if let Err(error) = crate::macos_file_drop::install(raw_window, move |paths, x, y| {
        let payload = serde_json::json!({ "paths": paths, "position": { "x": x, "y": y } });
        if let Err(error) = app_handle.emit_to(label.as_str(), "ferryx://file-drop", payload) {
            crate::macos_file_drop::trace_note(&format!("emit failed: {error}"));
            tracing::warn!("failed to forward file drop to the frontend: {error}");
        } else {
            crate::macos_file_drop::trace_note(&format!("emit: forwarded to window {label}"));
        }
    }) {
        crate::macos_file_drop::trace_note(&format!("install failed: {error}"));
        tracing::warn!("failed to install the macOS file drop destination: {error}");
    }

    Ok(())
}

#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
fn release_macos_window_drag_destination<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
) -> tauri::Result<()> {
    use objc2_app_kit::NSWindow;

    let raw_window = window.ns_window()?;
    if raw_window.is_null() {
        return Ok(());
    }

    // tao registers the NSWindow itself for `NSFilenamesPboardType` and its window delegate
    // answers every dragging message with YES, so AppKit hands a Finder file drag to the
    // window and never searches the view hierarchy. tao then reports it as
    // `WindowEvent::DroppedFile`, which tauri-runtime-wry does not translate into any Tauri
    // event, so the drop is silently discarded and wry's webview drag handler never runs.
    // Dropping the window-level registration lets the WKWebView be the dragging destination
    // again, which is what emits `tauri://drag-drop` for the frontend. Without this call the
    // whole file-drop pipeline is unreachable, so it must not be removed as a no-op.
    let ns_window = unsafe { &*(raw_window as *const NSWindow) };
    ns_window.unregisterDraggedTypes();

    Ok(())
}

/// Chromium engine panes on macOS are borderless windows of another app ordered directly above
/// the Ferryx window (`cef_engine`). Clicking a Ferryx window orders it in front of every other
/// app's windows while AppKit dispatches the mouse-down, without the window necessarily changing
/// key or main state (no `Focused` event), which left the engine windows behind it and their
/// panes blank. A mouse-up in an app window comes after that reorder has happened, so it puts
/// the shown engine windows back above it. Activation by other means (Cmd-Tab, the Dock) is
/// covered by the `Focused(true)` handler.
#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
fn install_macos_engine_raise_monitor<R: tauri::Runtime>(app: &tauri::App<R>) {
    use block2::RcBlock;
    use objc2_app_kit::{NSEvent, NSEventMask};
    use std::ptr::NonNull;

    let app_handle = app.handle().clone();
    let block = RcBlock::new(move |event_ptr: NonNull<NSEvent>| -> *mut NSEvent {
        let event = unsafe { event_ptr.as_ref() };
        if macos_app_window_by_number(&app_handle, event.windowNumber()).is_some() {
            crate::browser::cef_engine::raise_windows();
        }
        event_ptr.as_ptr()
    });
    let monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(
            NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp | NSEventMask::OtherMouseUp,
            &block,
        )
    };
    match monitor {
        Some(monitor) => std::mem::forget(monitor),
        None => tracing::warn!("could not install the engine window raise monitor"),
    }
}

#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
fn install_macos_browser_focus_monitor<R: tauri::Runtime>(
    app: &tauri::App<R>,
) -> tauri::Result<()> {
    use block2::RcBlock;
    use objc2_app_kit::{NSEvent, NSEventMask, NSWindow};
    use std::ptr::NonNull;

    let app_handle = app.handle().clone();
    let browser_manager = app.state::<Arc<browser::BrowserManager>>().inner().clone();
    let block = RcBlock::new(move |event_ptr: NonNull<NSEvent>| -> *mut NSEvent {
        let event = unsafe { event_ptr.as_ref() };
        if let Some(window) = macos_app_window_by_number(&app_handle, event.windowNumber()) {
            if let Ok(raw_window) = window.ns_window() {
                if !raw_window.is_null() {
                    let ns_window = unsafe { &*(raw_window as *const NSWindow) };
                    if let Some(browser_id) =
                        macos_hit_browser_guest(&browser_manager, ns_window, event)
                    {
                        // A mouse press is the user's own, never the echo of a programmatic focus.
                        browser_manager.expect_user_page_focus(Some(window.label()), &browser_id);
                        crate::ipc::browser::note_user_page_focused(
                            &app_handle,
                            &browser_manager,
                            Some(window.label()),
                            &browser_id,
                        );
                    } else {
                        browser_manager.clear_user_page_focus(Some(window.label()));
                    }
                }
            }
        }
        event_ptr.as_ptr()
    });

    let monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(
            NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown | NSEventMask::OtherMouseDown,
            &block,
        )
    };
    if let Some(monitor) = monitor {
        std::mem::forget(monitor);
    }

    Ok(())
}

#[cfg(all(target_os = "macos", feature = "native-terminal"))]
fn install_macos_terminal_focus_monitor<R: tauri::Runtime>(
    app: &tauri::App<R>,
) -> tauri::Result<()> {
    use block2::RcBlock;
    use objc2_app_kit::{NSEvent, NSEventMask, NSEventType, NSWindow};
    use std::ptr::NonNull;

    let app_handle = app.handle().clone();
    let surface_host = app
        .state::<NativeTerminalSurfaceHostState>()
        .inner()
        .clone();
    let focus_gate = crate::native_terminal::focus_gesture::PressReleaseFocusGate::new();
    let block = RcBlock::new(move |event_ptr: NonNull<NSEvent>| -> *mut NSEvent {
        let event = unsafe { event_ptr.as_ref() };
        if let Some(window) = macos_app_window_by_number(&app_handle, event.windowNumber()) {
            if let Ok(raw_window) = window.ns_window() {
                if !raw_window.is_null() {
                    let ns_window = unsafe { &*(raw_window as *const NSWindow) };
                    if let Some(content_view) = ns_window.contentView() {
                        let location = event.locationInWindow();
                        let content_height = content_view.bounds().size.height;
                        let logical_x = location.x;
                        let logical_y = content_height - location.y;
                        let hit = macos_window_session_at(
                            &app_handle,
                            &surface_host,
                            &window,
                            logical_x,
                            logical_y,
                        );
                        if event.r#type() == NSEventType::LeftMouseDown {
                            focus_gate.press(hit);
                        } else if let Some(session_id) = focus_gate.release(hit) {
                            let _ = app_handle.emit_to(
                                window.label(),
                                NATIVE_TERMINAL_FOCUS_EVENT,
                                &session_id,
                            );
                        }
                    }
                }
            }
        }
        event_ptr.as_ptr()
    });

    let monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(
            NSEventMask::LeftMouseDown | NSEventMask::LeftMouseUp,
            &block,
        )
    };
    if let Some(monitor) = monitor {
        std::mem::forget(monitor);
    }

    Ok(())
}

/// Coalesces redundant main-thread scroll renders per session while preserving every
/// synchronous VT scroll delta applied in the event monitor.
#[cfg(any(all(target_os = "macos", feature = "native-terminal"), test))]
#[derive(Default, Clone)]
struct ScrollRenderCoalescer {
    pending: std::sync::Arc<
        parking_lot::Mutex<
            std::collections::HashMap<String, std::sync::Arc<std::sync::atomic::AtomicBool>>,
        >,
    >,
}

#[cfg(any(all(target_os = "macos", feature = "native-terminal"), test))]
impl ScrollRenderCoalescer {
    fn try_schedule(
        &self,
        session_id: &str,
    ) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        let flag =
            {
                let mut map = self.pending.lock();
                if map.len() > 64 {
                    map.retain(|_, flag| flag.load(std::sync::atomic::Ordering::Acquire));
                }
                std::sync::Arc::clone(map.entry(session_id.to_string()).or_insert_with(|| {
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))
                }))
            };
        if !flag.swap(true, std::sync::atomic::Ordering::AcqRel) {
            Some(flag)
        } else {
            None
        }
    }
}

#[cfg(all(target_os = "macos", feature = "native-terminal"))]
fn install_macos_terminal_scroll_monitor<R: tauri::Runtime>(
    app: &tauri::App<R>,
    daemon_client: Arc<DaemonClient>,
) -> tauri::Result<()> {
    use block2::RcBlock;
    use objc2_app_kit::{NSEvent, NSEventMask, NSEventModifierFlags, NSWindow};
    use std::ptr::{self, NonNull};

    let app_handle = app.handle().clone();
    let surface_host = app
        .state::<NativeTerminalSurfaceHostState>()
        .inner()
        .clone();
    let scroll_coalescer = ScrollRenderCoalescer::default();
    let block = RcBlock::new(move |event_ptr: NonNull<NSEvent>| -> *mut NSEvent {
        let event = unsafe { event_ptr.as_ref() };
        if let Some(window) = macos_app_window_by_number(&app_handle, event.windowNumber()) {
            if let Ok(raw_window) = window.ns_window() {
                if !raw_window.is_null() {
                    let ns_window = unsafe { &*(raw_window as *const NSWindow) };
                    {
                        if let Some(content_view) = ns_window.contentView() {
                            let location = event.locationInWindow();
                            let content_height = content_view.bounds().size.height;
                            let logical_x = location.x;
                            let logical_y = content_height - location.y;
                            // A DOM overlay above the surface owns the wheel, so the event must
                            // reach WebKit: claiming it here would leave the overlay scrollable
                            // only by dragging its scrollbar.
                            let session_id = match crate::native_terminal::native_wheel_dispatch(
                                surface_host.dom_overlay_owns_input(),
                                macos_window_session_at(
                                    &app_handle,
                                    &surface_host,
                                    &window,
                                    logical_x,
                                    logical_y,
                                ),
                            ) {
                                crate::native_terminal::NativeWheelDispatch::PassThrough => {
                                    return event_ptr.as_ptr();
                                }
                                crate::native_terminal::NativeWheelDispatch::Terminal(
                                    session_id,
                                ) => session_id,
                            };
                            {
                                let delta_y = event.scrollingDeltaY();
                                let has_precise = event.hasPreciseScrollingDeltas();
                                let rows = crate::native_terminal::macos_wheel_scroll_rows(
                                    delta_y,
                                    has_precise,
                                );
                                if rows != 0 {
                                    let flags = event.modifierFlags();
                                    let modifiers = crate::native_terminal::KeyModifiers {
                                        shift: flags.contains(NSEventModifierFlags::Shift),
                                        ctrl: flags.contains(NSEventModifierFlags::Control),
                                        alt: flags.contains(NSEventModifierFlags::Option),
                                        super_key: flags.contains(NSEventModifierFlags::Command),
                                        caps_lock: flags.contains(NSEventModifierFlags::CapsLock),
                                        num_lock: false,
                                    };
                                    let bounds = surface_host.session_logical_bounds(&session_id);
                                    let cell_metrics =
                                        surface_host.session_cell_metrics(&session_id);

                                    let outcome =
                                        surface_host.with_session_terminal(&session_id, |term| {
                                            crate::native_terminal::compute_wheel_outcome(
                                                term,
                                                bounds.as_ref(),
                                                cell_metrics.as_ref(),
                                                logical_x,
                                                logical_y,
                                                rows,
                                                modifiers,
                                            )
                                        });

                                    match outcome {
                                        Ok(crate::native_terminal::TerminalWheelOutcome::WritePty(bytes)) => {
                                            let daemon = daemon_client.clone();
                                            let sid = session_id.clone();
                                            // A remote (SSH/paired) session only accepts input
                                            // tagged with its observed generation; an untagged
                                            // write is refused and the wheel report is lost.
                                            let generation =
                                                surface_host.session_remote_generation(&session_id);
                                            tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
                                                if let Err(error) = daemon
                                                    .write_terminal_at_generation(&sid, generation, bytes)
                                                    .await
                                                {
                                                    tracing::warn!(session_id = %sid, %error, "Native wheel input rejected");
                                                }
                                            }));
                                        }
                                        Ok(crate::native_terminal::TerminalWheelOutcome::ScrollViewport(behavior))
                                            if ipc::native_terminal::scroll_attached_native_terminal(
                                                &surface_host,
                                                &session_id,
                                                behavior,
                                            )
                                            .is_ok() =>
                                        {
                                            if let Some(pending_flag) =
                                                scroll_coalescer.try_schedule(&session_id)
                                            {
                                                let clear_on_err = Arc::clone(&pending_flag);
                                                let surface_window = window.clone();
                                                let state_inner = surface_host.clone();
                                                let session_id_clone = session_id.clone();
                                                if window
                                                    .run_on_main_thread(move || {
                                                        // Clear before rendering so a scroll tick
                                                        // arriving during/after this render schedules
                                                        // a fresh frame.
                                                        pending_flag.store(
                                                            false,
                                                            std::sync::atomic::Ordering::Release,
                                                        );
                                                        match state_inner
                                                            .session_logical_bounds(&session_id_clone)
                                                        {
                                                            Some(logical_bounds) => {
                                                                let _ = state_inner.render(
                                                                    &surface_window,
                                                                    crate::native_terminal::surface_host::NativeTerminalBoundsRequest {
                                                                        session_id: session_id_clone,
                                                                        bounds: logical_bounds,
                                                                    },
                                                                );
                                                            }
                                                            None => {
                                                                let _ = state_inner.get_receipt(
                                                                    &surface_window,
                                                                    &session_id_clone,
                                                                );
                                                            }
                                                        }
                                                    })
                                                    .is_err()
                                                {
                                                    clear_on_err.store(
                                                        false,
                                                        std::sync::atomic::Ordering::Release,
                                                    );
                                                }
                                            }
                                        }
                                        Ok(crate::native_terminal::TerminalWheelOutcome::None) => {}
                                        Ok(crate::native_terminal::TerminalWheelOutcome::ScrollViewport(_)) => {
                                            // The guard above already accepted every applied scroll,
                                            // so this is a surface that detached mid-gesture.
                                            tracing::debug!(
                                                session_id = %session_id,
                                                "Native wheel scroll dropped: surface detached"
                                            );
                                        }
                                        Err(error) => {
                                            tracing::warn!(
                                                session_id = %session_id,
                                                %error,
                                                "Native wheel outcome failed"
                                            );
                                        }
                                    }
                                }
                                return ptr::null_mut();
                            }
                        }
                    }
                }
            }
        }
        event_ptr.as_ptr()
    });

    let monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::ScrollWheel, &block)
    };
    if let Some(monitor) = monitor {
        std::mem::forget(monitor);
    }

    Ok(())
}

#[cfg(feature = "desktop")]
async fn fetch_and_ingest_panel_snapshot<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    daemon_client: &DaemonClient,
    cancel: &tokio_util::sync::CancellationToken,
) {
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        res = daemon_client.send_request(
            crate::daemon::protocol::DaemonRequest::SupervisorReadV1 {
                request: crate::daemon::protocol::SupervisorReadAction::Panel,
                supervisor_id: None,
            },
        ) => res,
    };
    if let Ok(crate::daemon::protocol::DaemonResponse::SupervisorReadV1Ok { value }) = response {
        if let Some(actor) = app.try_state::<DesktopNotificationActor>() {
            actor.ingest_panel_fallback(value);
        }
    }
}

#[cfg(feature = "desktop")]
/// Relays desktop-directed remote gateway events from the daemon (which owns the
/// gateway) into Tauri events the frontend already listens for. Without this the
/// remote client's selection requests never reach the desktop.
fn start_remote_event_bridge<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    daemon_client: Arc<DaemonClient>,
) {
    tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
        // Retry quickly after a daemon restart or handover, backing off to 3s while it stays down.
        const INITIAL_RETRY: std::time::Duration = std::time::Duration::from_millis(100);
        const MAX_RETRY: std::time::Duration = std::time::Duration::from_secs(3);
        let mut retry = INITIAL_RETRY;
        // Guests talking into the host's virtual microphone, as the daemon last reported them.
        #[cfg(feature = "remote-desktop")]
        let guests_tx = {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let app = app.clone();
            tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
                let mut talking: Vec<String> = Vec::new();
                while let Some(current) = rx.recv().await {
                    crate::ipc::remote_desktop_host::follow_mic_guests(&app, &mut talking, current)
                        .await;
                }
            }));
            tx
        };
        loop {
            match daemon_client
                .subscribe_remote_events_as_lock_aware_desktop_with_capabilities(vec![
                    crate::daemon::protocol::BROWSER_SYNC_CAPABILITY.to_string(),
                    crate::daemon::protocol::BROWSER_REGISTRY_CAPABILITY.to_string(),
                ])
                .await
            {
                Ok((events, daemon_capabilities)) => {
                    crate::ipc::browser_sync::set_daemon_browser_sync_active(
                        !crate::ipc::browser_sync::should_run_app_sync_loop(&daemon_capabilities),
                    );
                    // Acquire single-writer authority lock and reload any daemon-side edits to
                    // `<data>/browser/agent-authority.json` now that the desktop app is attached.
                    tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
                        let data_dir = crate::browser::agent::runtime::production_data_dir();
                        if let Err(error) = crate::browser::agent::runtime::reacquire_authority(
                            data_dir.as_deref(),
                            crate::browser::agent::runtime::AUTHORITY_HANDOVER_TIMEOUT,
                        )
                        .await
                        {
                            tracing::warn!(
                                %error,
                                "desktop browser agent authority reacquire on daemon attach failed"
                            );
                        }
                    }));
                    let _ = app.emit("desktop_local_projects_resync", ());
                    if daemon_capabilities
                        .iter()
                        .any(|cap| cap == crate::daemon::protocol::BROWSER_REGISTRY_CAPABILITY)
                    {
                        let _ = app.emit(
                            crate::daemon::protocol::DAEMON_EVENT_BROWSER_REGISTRY_CHANGED,
                            serde_json::json!({ "revision": 0, "resync": true }),
                        );
                    }
                    let opened = std::time::Instant::now();
                    let daemon_confirmed_modern =
                        Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let conn_cancel = tokio_util::sync::CancellationToken::new();

                    // Re-sync desktop presence on every remote-event stream connect/reconnect and
                    // seed DesktopNotificationActor with one initial Panel snapshot. When the
                    // daemon handles `UpdateDesktopPresence` natively it is confirmed modern, so we
                    // still run the one-shot seed but never start the 3s legacy polling loop.
                    {
                        let poll_app = app.clone();
                        let poll_client = Arc::clone(&daemon_client);
                        let poll_modern = Arc::clone(&daemon_confirmed_modern);
                        let poll_cancel = conn_cancel.clone();
                        tauri::async_runtime::spawn(async move {
                            let actor_opt = poll_app
                                .try_state::<DesktopNotificationActor>()
                                .map(|state| state.inner().clone());
                            if let Some(actor) = actor_opt {
                                let modern = tokio::select! {
                                    biased;
                                    _ = poll_cancel.cancelled() => return,
                                    res = actor.resync_presence() => res,
                                };
                                if modern {
                                    poll_modern.store(true, std::sync::atomic::Ordering::Release);
                                    fetch_and_ingest_panel_snapshot(
                                        &poll_app,
                                        &poll_client,
                                        &poll_cancel,
                                    )
                                    .await;
                                    return;
                                }
                            }
                            fetch_and_ingest_panel_snapshot(&poll_app, &poll_client, &poll_cancel)
                                .await;
                            tokio::select! {
                                biased;
                                _ = poll_cancel.cancelled() => return,
                                _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                            }
                            while !poll_modern.load(std::sync::atomic::Ordering::Acquire) {
                                fetch_and_ingest_panel_snapshot(
                                    &poll_app,
                                    &poll_client,
                                    &poll_cancel,
                                )
                                .await;
                                tokio::select! {
                                    biased;
                                    _ = poll_cancel.cancelled() => break,
                                    _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => {}
                                }
                            }
                        });
                    }

                    // Coalesced/debounced one-shot Panel fetch for `panel.resync` events.
                    let resync_pending = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let resync_notify = Arc::new(tokio::sync::Notify::new());
                    {
                        let resync_app = app.clone();
                        let resync_client = Arc::clone(&daemon_client);
                        let resync_cancel = conn_cancel.clone();
                        let pending = Arc::clone(&resync_pending);
                        let notify = Arc::clone(&resync_notify);
                        tauri::async_runtime::spawn(async move {
                            const RESYNC_DEBOUNCE: std::time::Duration =
                                std::time::Duration::from_millis(150);
                            loop {
                                if !pending.swap(false, std::sync::atomic::Ordering::AcqRel) {
                                    tokio::select! {
                                        biased;
                                        _ = resync_cancel.cancelled() => break,
                                        _ = notify.notified() => continue,
                                    }
                                }
                                tokio::select! {
                                    biased;
                                    _ = resync_cancel.cancelled() => break,
                                    _ = tokio::time::sleep(RESYNC_DEBOUNCE) => {}
                                }
                                pending.store(false, std::sync::atomic::Ordering::Release);
                                fetch_and_ingest_panel_snapshot(
                                    &resync_app,
                                    &resync_client,
                                    &resync_cancel,
                                )
                                .await;
                            }
                        });
                    }

                    let relay_app = app.clone();
                    let relay_modern = Arc::clone(&daemon_confirmed_modern);
                    let relay_resync_pending = Arc::clone(&resync_pending);
                    let relay_resync_notify = Arc::clone(&resync_notify);
                    let relay = move |event: crate::daemon::protocol::DaemonRemoteEvent| {
                        if event.event
                            == crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                        {
                            relay_modern.store(true, std::sync::atomic::Ordering::Release);
                        }
                        if event.event == crate::daemon::server::SUPERVISOR_PANEL_EVENT
                            && event
                                .payload
                                .get("type")
                                .and_then(serde_json::Value::as_str)
                                == Some("panel.resync")
                        {
                            relay_resync_pending.store(true, std::sync::atomic::Ordering::Release);
                            relay_resync_notify.notify_one();
                        }
                        if matches!(
                            event.event.as_str(),
                            crate::daemon::protocol::DAEMON_EVENT_TERMINAL_BELL
                                | crate::daemon::protocol::DAEMON_EVENT_DESKTOP_NOTIFICATION
                                | crate::daemon::protocol::DAEMON_EVENT_COMMAND_FINISHED
                                | crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
                                | crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_REMOVED
                                | crate::daemon::protocol::DAEMON_EVENT_SESSION_EXITED
                                | crate::daemon::server::SUPERVISOR_PANEL_EVENT
                                | crate::vault::broker_host::VAULT_APPROVALS_EVENT
                        ) {
                            if let Some(actor) = relay_app.try_state::<DesktopNotificationActor>() {
                                actor.ingest_remote_event(event.clone());
                            }
                        }
                        if event.event
                            == crate::ipc::paired_host::PAIRED_HOST_INVENTORY_CHANGED_EVENT
                        {
                            if let Some(forwards) = relay_app
                                .try_state::<crate::ipc::paired_forward::PairedPortForwards>(
                            ) {
                                forwards.reconcile_inventory_payload(&event.payload);
                            }
                            let event_type = event
                                .payload
                                .get("type")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_ascii_lowercase();
                            let host_obj = event
                                .payload
                                .get("host")
                                .and_then(serde_json::Value::as_object);
                            let unpaired = host_obj
                                .and_then(|h| h.get("authStatus"))
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|status| status != "paired");
                            if matches!(
                                event_type.as_str(),
                                "remove"
                                    | "removed"
                                    | "revoke"
                                    | "revoked"
                                    | "forget"
                                    | "forgotten"
                            ) || unpaired
                            {
                                if let Some(host_id) = event
                                    .payload
                                    .get("hostId")
                                    .and_then(serde_json::Value::as_str)
                                    .or_else(|| {
                                        host_obj
                                            .and_then(|h| h.get("hostId"))
                                            .and_then(serde_json::Value::as_str)
                                    })
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    crate::ipc::remote_localhost_forward::reap_host_best_effort(
                                        crate::ipc::remote_localhost_forward::RemoteForwardHostKind::Paired,
                                        host_id.to_owned(),
                                    );
                                }
                            }
                        }
                        crate::ipc::debug::record_webview_emit(&event.event, &event.payload);
                        if let Err(error) = relay_app.emit(event.event.as_str(), event.payload) {
                            tracing::debug!("Failed to relay remote event: {error}");
                        }
                    };
                    #[cfg(feature = "remote-desktop")]
                    crate::ipc::remote_desktop_host::follow_mic_stream(
                        crate::ipc::remote_desktop_host::current_mic_guests(&daemon_client),
                        events,
                        &guests_tx,
                        relay,
                    )
                    .await;
                    #[cfg(not(feature = "remote-desktop"))]
                    {
                        let mut events = events;
                        let relay = relay;
                        while let Some(event) = events.recv().await {
                            relay(event);
                        }
                    }
                    conn_cancel.cancel();
                    // Only a subscription that stayed up resets the backoff: the daemon sends an
                    // event right after accepting, so one that accepts and closes must not spin.
                    if opened.elapsed() >= MAX_RETRY {
                        retry = INITIAL_RETRY;
                    }
                }
                Err(error) => {
                    tracing::debug!("Remote event subscription unavailable: {error}");
                }
            }
            // The daemon restarts independently of the GUI; resubscribe instead
            // of leaving remote selections permanently unroutable.
            tokio::time::sleep(retry).await;
            retry = (retry * 2).min(MAX_RETRY);
        }
    }));
}

#[cfg(feature = "desktop")]
/// Wire notification-click routing at app setup.
///
/// Installs the app-wide wake sink into [`DesktopNotificationActor::handle_os_click`]
/// and, on macOS, installs the `UNUserNotificationCenter` delegate.
fn install_notification_activation_routing<R: tauri::Runtime>(
    app: &tauri::App<R>,
    activations: Arc<NotificationActivations>,
) -> tauri::Result<()> {
    let app_handle = app.handle().clone();
    activations.set_wake_sink(Arc::new(move |activation| {
        if let Some(actor) = app_handle.try_state::<DesktopNotificationActor>() {
            actor.handle_os_click(activation);
        } else {
            window_registry::dispatch_attention_navigation(&app_handle, activation.target, None);
        }
    }));

    #[cfg(target_os = "macos")]
    {
        if let Some(delegate) = notification::install_macos_notification_delegate(activations) {
            app.manage(delegate);
        }
    }

    Ok(())
}

#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
fn qa_primary_window_profile(
    barrier_dir: &str,
    run_id: &str,
) -> Result<std::path::PathBuf, String> {
    use std::path::Path;
    let barriers = Path::new(barrier_dir);
    if run_id.trim().is_empty()
        || barriers.file_name().and_then(|name| name.to_str()) != Some("barriers")
    {
        return Err("QA primary window requires a run id and isolated barriers directory".into());
    }
    let root = barriers
        .parent()
        .ok_or_else(|| "QA barriers directory has no profile root".to_string())?;
    if !barriers.is_dir() || root.file_name().and_then(|name| name.to_str()) != Some(run_id) {
        return Err("QA barrier directory does not match the isolated run profile".into());
    }
    Ok(root.join("webview"))
}

#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
fn configure_qa_primary_window<R: tauri::Runtime>(
    context: &mut tauri::Context<R>,
    profile: &std::path::Path,
) -> Result<(), String> {
    let window = context
        .config_mut()
        .app
        .windows
        .iter_mut()
        .find(|window| window.label == window_registry::PRIMARY_WINDOW_LABEL)
        .ok_or_else(|| "QA config has no main window".to_string())?;
    window.create = false;
    QA_PRIMARY_WINDOW_PROFILE.with(|slot| *slot.borrow_mut() = Some(profile.to_path_buf()));
    Ok(())
}

#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
thread_local! {
    static QA_PRIMARY_WINDOW_PROFILE: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Stops Tauri from creating the main window from config, so setup can build it with an
/// isolated data folder (see [`build_isolated_main_window`]).
#[cfg(feature = "desktop")]
fn defer_main_window<R: tauri::Runtime>(context: &mut tauri::Context<R>) {
    if let Some(window) = context
        .config_mut()
        .app
        .windows
        .iter_mut()
        .find(|window| window.label == window_registry::PRIMARY_WINDOW_LABEL)
    {
        window.create = false;
    }
}

/// Builds the main window from config with its webview data in the shared webview folder
/// (`browser::data_paths::shared_webview_dir`: under `FERRYX_DATA_DIR`, or the adopted WebView2
/// folder override): the WebView2 user data folder (otherwise `%LOCALAPPDATA%\<identifier>`),
/// the WebKitGTK data dir, or on macOS a website data store of its own.
#[cfg(feature = "desktop")]
fn build_isolated_main_window<R: tauri::Runtime>(app: &tauri::App<R>) -> tauri::Result<()> {
    let Some(data_dir) = crate::browser::data_paths::shared_webview_dir(
        std::env::var_os("FERRYX_DATA_DIR").as_deref(),
    ) else {
        return Ok(());
    };
    let Some(config) = app
        .config()
        .app
        .windows
        .iter()
        .find(|window| window.label == window_registry::PRIMARY_WINDOW_LABEL)
        .cloned()
    else {
        return Ok(());
    };
    let builder = tauri::WebviewWindowBuilder::from_config(app, &config)?;
    #[cfg(not(target_os = "macos"))]
    let builder = builder.data_directory(data_dir);
    #[cfg(target_os = "macos")]
    let builder =
        builder.data_store_identifier(crate::browser::data_paths::data_store_identifier(&data_dir));
    builder.build()?;
    Ok(())
}

/// Launch options passed from `main.rs` into the desktop GUI runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GuiRunOptions {
    pub demo: bool,
}

/// Tauri managed state indicating whether the current GUI process was launched with `--demo`.
/// When `true`, session persistence writes are safe no-ops and background daemon connections are
/// skipped so live user sessions and `session_state.json` remain untouched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DemoModeState(pub bool);

impl DemoModeState {
    pub fn is_demo(self) -> bool {
        self.0
    }
}

#[cfg(feature = "desktop")]
pub fn create_app<R: tauri::Runtime>(builder: tauri::Builder<R>) -> tauri::Builder<R> {
    create_app_with_options(builder, GuiRunOptions::default())
}

/// Tells every window that a write was refused because another device holds the input.
#[cfg(feature = "desktop")]
fn install_input_held_emitter<R: tauri::Runtime>(app: tauri::AppHandle<R>) {
    use tauri::Emitter as _;
    use tokio::sync::broadcast::error::RecvError;
    let mut held = ferryx_daemon_client::ipc::terminal::subscribe_input_held();
    tauri::async_runtime::spawn(async move {
        loop {
            match held.recv().await {
                Ok(held) => {
                    if let Err(error) = app.emit("ferryx-input-held", held) {
                        tracing::warn!("input-held event failed: {error}");
                    }
                }
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return,
            }
        }
    });
}

#[cfg(feature = "desktop")]
pub fn create_app_with_options<R: tauri::Runtime>(
    builder: tauri::Builder<R>,
    options: GuiRunOptions,
) -> tauri::Builder<R> {
    let demo_mode = options.demo;
    let daemon_client = Arc::new(DaemonClient::new());
    let bridge_daemon_client = Arc::clone(&daemon_client);
    let remote_manager = Arc::new(ipc::remote::RemoteGatewayManager::from_daemon(Arc::clone(
        &daemon_client,
    )));
    let workspace_registry = WorkspaceRegistry::new();
    // Thread-safe bridge from OS notification click callbacks to DesktopNotificationActor.
    let notification_activations = Arc::new(NotificationActivations::new());
    let browser_manager = Arc::new(browser::BrowserManager::new());
    let browser_cli_manager = Arc::clone(&browser_manager);
    let driver_broker = Arc::new(browser::remote_driver::RemoteDriverBroker::new());
    let browser_remote_service = Arc::new(browser::remote_service::BrowserRemoteService::new(
        (*browser_manager).clone(),
        Arc::clone(&driver_broker),
    ));
    let in_process_backend = Arc::new(
        crate::remote::browser_backend::InProcessBrowserServiceBackend::new(
            Arc::clone(&browser_remote_service),
            Arc::clone(&browser_manager),
        ),
    );
    remote_manager.set_browser_backend(Arc::clone(&in_process_backend)
        as Arc<dyn crate::remote::browser_backend::RemoteBrowserBackend>);
    let in_process_backend_setup = Arc::clone(&in_process_backend);
    let browser_remote_service_setup = Arc::clone(&browser_remote_service);
    // A failed loopback bind must not take the app down: run without previews, and
    // the preview commands answer `previewServiceUnavailable` instead.
    let file_preview_service = match tauri::async_runtime::block_on(
        crate::ipc::file_preview::FilePreviewService::start(),
    ) {
        Ok(service) => Some(service),
        Err(error) => {
            tracing::error!(%error, "File preview service failed to start; previews are disabled");
            None
        }
    };
    #[cfg(feature = "native-terminal")]
    let native_terminal_surface_host = NativeTerminalSurfaceHostState::default();
    let setup_activations = Arc::clone(&notification_activations);
    #[cfg(all(target_os = "macos", feature = "native-terminal"))]
    let scroll_daemon_client = Arc::clone(&daemon_client);
    // P10/P11: the cleanup + pending-create reapers must run from a real
    // process lifecycle, not only from tests.
    let cleanup_reaper_client = Arc::clone(&daemon_client);
    let pending_create_reaper_client = Arc::clone(&daemon_client);
    // Task 3 (local-split-qa): the private QA barrier channel for the GUI lane.
    // The pane-liveness runner launches this GUI with NO arguments and hands
    // the channel over through the private inherited env only, so a normal
    // launch installs nothing at all.
    #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
    let qa_boot_daemon_client = Arc::clone(&daemon_client);
    // Consumed by the setup hook below, which spawns the periodic worktree
    // rescan task; kept as a separate clone so `.manage(workspace_registry)`
    // below still owns the managed instance.
    let worktree_rescan_registry = workspace_registry.clone();
    // Rate limit for web content-process recovery reloads, shared by every webview.
    #[cfg(target_os = "macos")]
    let webview_crash_guard =
        std::sync::Arc::new(crate::webview_recovery::WebviewCrashLoopGuard::default());

    // Exactly one canonical workspace is registered for the startup root; the
    // legacy `default` alias is intentionally not registered, and persisted
    // clients asking for it are resolved to this ID instead.
    if let Err(error) = ipc::project::initial_project(&workspace_registry) {
        tracing::debug!(
            "Current directory is not a registrable ferryx workspace: {}",
            error
        );
    }

    let builder = builder.on_window_event(|window, event| {
        match event {
            tauri::WindowEvent::Destroyed => {
                crate::ipc::display_refresh::global_refresh_hub().remove_window(window.label());
                crate::ipc::mail_window::note_mail_popout_destroyed(window);
                #[cfg(feature = "remote-desktop")]
                if let Some(rd_state) =
                    window.try_state::<crate::ipc::remote_desktop::RemoteDesktopState>()
                {
                    rd_state.end_page(window.label());
                }
                handle_window_destroyed(window)
            }
            tauri::WindowEvent::Focused(true)
                if window_registry::is_app_window_label(window.label()) =>
            {
                if let Some(registry) = window.try_state::<window_registry::WindowRegistry>() {
                    registry.note_focused(window.label());
                }
                // PTY size policy: the focused window drives the size of the sessions it shows.
                #[cfg(feature = "native-terminal")]
                if let Some(surfaces) = window.try_state::<NativeTerminalSurfaceHostState>() {
                    surfaces.note_window_focused(window.label());
                }
                #[cfg(target_os = "windows")]
                crate::ipc::browser::forward_frame_focus(window);
            }
            tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
                crate::ipc::window::note_window_geometry_changed(window);
            }
            tauri::WindowEvent::CloseRequested { .. } => {
                crate::ipc::window::note_window_close_requested(window);
                #[cfg(target_os = "macos")]
                end_macos_dialog_sheets(window);
            }
            _ => {}
        }
        // Route app window focus/destroy into DesktopNotificationActor (ignoring popouts/guest panes).
        if window_registry::is_app_window_label(window.label()) {
            match event {
                tauri::WindowEvent::Focused(focused) => {
                    #[cfg(feature = "remote-desktop")]
                    if let Some(rd_state) =
                        window.try_state::<crate::ipc::remote_desktop::RemoteDesktopState>()
                    {
                        rd_state.note_window_focus(window.label(), *focused);
                    }
                    if let Some(actor) = window.try_state::<DesktopNotificationActor>() {
                        actor.observe_window_focus(window.label(), *focused);
                    }
                }
                tauri::WindowEvent::Destroyed => {
                    window_registry::forget_attention_navigation_window(
                        window.app_handle(),
                        window.label(),
                    );
                    if let Some(actor) = window.try_state::<DesktopNotificationActor>() {
                        actor.observe_window_closed(window.label());
                    }
                }
                _ => {}
            }
        }
        // The GUI watchdog paces its heartbeat by window visibility and focus.
        // Moving or resizing a window does not change focus or minimized state; skipping
        // Moved/Resized avoids synchronous window-enumeration storms at 120 Hz during drags.
        if window_registry::is_app_window_label(window.label())
            && matches!(
                event,
                tauri::WindowEvent::Focused(_) | tauri::WindowEvent::Destroyed
            )
        {
            if let Some(watchdog) = window.try_state::<crate::watchdog::WatchdogHandle>() {
                watchdog.observe_windows(window.app_handle());
            }
        }
        // A move, resize or scale change may land the window on another monitor.
        if matches!(
            event,
            tauri::WindowEvent::Moved(_)
                | tauri::WindowEvent::Resized(_)
                | tauri::WindowEvent::ScaleFactorChanged { .. }
        ) {
            requery_display_refresh(window);
        }
        // Chromium panes on macOS are separate windows that must follow their app window.
        #[cfg(all(feature = "desktop", target_os = "macos"))]
        if window_registry::is_app_window_label(window.label())
            && matches!(
                event,
                tauri::WindowEvent::Moved(_)
                    | tauri::WindowEvent::Resized(_)
                    | tauri::WindowEvent::Focused(true)
            )
        {
            if let Some(manager) =
                window.try_state::<std::sync::Arc<crate::browser::BrowserManager>>()
            {
                crate::ipc::browser::follow_app_window(window, manager.inner());
            }
        }
        #[cfg(target_os = "macos")]
        if let tauri::WindowEvent::DragDrop(drag_event) = event {
            static SWITCH_DEBUG_ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let switch_debug = *SWITCH_DEBUG_ENABLED.get_or_init(|| {
                crate::ipc::debug::switch_debug_sink_enabled(
                    cfg!(debug_assertions),
                    std::env::var("FERRYX_SWITCH_DEBUG").ok().as_deref(),
                )
            });
            if switch_debug {
                let wall_time_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                let details = match drag_event {
                    tauri::DragDropEvent::Enter { paths, position } => serde_json::json!({
                        "label": window.label(),
                        "kind": "enter",
                        "pathCount": paths.len(),
                        "paths": paths,
                        "position": { "x": position.x, "y": position.y },
                    }),
                    tauri::DragDropEvent::Over { position } => serde_json::json!({
                        "label": window.label(),
                        "kind": "over",
                        "position": { "x": position.x, "y": position.y },
                    }),
                    tauri::DragDropEvent::Drop { paths, position } => serde_json::json!({
                        "label": window.label(),
                        "kind": "drop",
                        "pathCount": paths.len(),
                        "paths": paths,
                        "position": { "x": position.x, "y": position.y },
                    }),
                    tauri::DragDropEvent::Leave => serde_json::json!({
                        "label": window.label(),
                        "kind": "leave",
                    }),
                    _ => serde_json::json!({
                        "label": window.label(),
                        "kind": "unknown",
                    }),
                };
                let record = serde_json::json!({
                    "runId": "rust-monitor",
                    "sequence": 0,
                    "event": "terminal.surface.dragdrop.window_event",
                    "wallTimeMs": wall_time_ms,
                    "details": details
                });
                crate::ipc::debug::log_native_switch_debug(record);
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = event;
    });
    // Installing this hook replaces `tauri-runtime-wry`'s built-in fallback reload for EVERY
    // webview, so the hook itself reloads app windows and `browser-*` guest webviews alike.
    #[cfg(target_os = "macos")]
    let builder = builder.on_web_content_process_terminate(move |webview| {
        let _ = crate::webview_recovery::handle_web_content_process_terminated(
            webview,
            &webview_crash_guard,
            std::time::Instant::now(),
        );
    });
    let builder = builder
        .setup(move |app| {
            // First, so everything below sees the main window exactly as in a normal run.
            // The QA primary window builds its own main window below.
            #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
            let qa_window = QA_PRIMARY_WINDOW_PROFILE.with(|slot| slot.borrow().is_some());
            #[cfg(not(all(feature = "local-split-qa", feature = "native-terminal")))]
            let qa_window = false;
            if !qa_window
                && app
                    .get_webview_window(window_registry::PRIMARY_WINDOW_LABEL)
                    .is_none()
            {
                build_isolated_main_window(app)?;
            }
            // Seeds every window's refresh rate and follows stationary monitor mode switches.
            crate::ipc::display_refresh::install_platform_refresh_observer(app.handle());
            crate::ipc::apple_speech::install_platform_speech_backend();
            // Bridge-kind changes happen outside any webview callback (Windows upgrades from
            // the async CDP leak probe), so the manager publishes them as browser_state_changed.
            crate::ipc::browser::install_browser_state_emitter(
                app.handle(),
                app.state::<Arc<browser::BrowserManager>>().inner(),
            );
            crate::ipc::daemon_update::install_deferred_update_emitter(app.handle());
            install_input_held_emitter(app.handle().clone());
            crate::browser::site_permissions::init(
                app.handle(),
                Arc::clone(app.state::<Arc<browser::BrowserManager>>().inner()),
            );
            // Chromium engine tabs have no page-world push channel, so their Now Playing state
            // is polled through the same page-script path.
            crate::browser::media::install_engine_media_poller(
                app.handle().clone(),
                Arc::clone(app.state::<Arc<browser::BrowserManager>>().inner()),
            );
            #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
            if let Some(profile) = QA_PRIMARY_WINDOW_PROFILE.with(|slot| slot.borrow_mut().take()) {
                let window_config = app
                    .config()
                    .app
                    .windows
                    .iter()
                    .find(|window| window.label == window_registry::PRIMARY_WINDOW_LABEL)
                    .ok_or_else(|| std::io::Error::other("QA config has no main window"))?;
                tauri::WebviewWindowBuilder::from_config(app, window_config)?
                    .data_directory(profile)
                    .build()?;
            }
            // Register this build for the next login and, only when no daemon owner exists, hand
            // the daemon's lifetime to the supervisor before a terminal can ask for one. An alive
            // or unidentifiable owner is never reloaded or replaced (owner admission). A failure
            // is not fatal: the client falls back to spawning a detached daemon. The demo runs
            // without a daemon, so it must not register or start one.
            if !demo_mode {
                tauri::async_runtime::spawn_blocking(ferryx_foundation::task::boxed_job(|| {
                    match crate::daemon::supervisor::ensure_if_absent() {
                        Ok(started) => tracing::info!(
                            started,
                            supported = crate::daemon::supervisor::supported(),
                            "Daemon supervisor armed"
                        ),
                        Err(error) => tracing::warn!(
                            %error,
                            "Could not arm the daemon supervisor; the daemon will be spawned detached"
                        ),
                    }
                }));
            }
            #[cfg(not(target_os = "linux"))]
            {
                // A menu the platform refuses must not stop the app: the palette and the
                // shortcuts help dialog list the same commands.
                if let Err(error) = install_app_menu(app.handle(), &[]) {
                    tracing::error!(?error, "Could not install the app menu");
                }
                install_app_menu_event_handler(app.handle());
            }
            #[cfg(target_os = "macos")]
            install_macos_key_monitor(app)?;
            #[cfg(target_os = "macos")]
            install_macos_browser_focus_monitor(app)?;
            #[cfg(feature = "remote-desktop")]
            crate::rd_input_capture::init(
                app.handle(),
                app.state::<ipc::remote_desktop::RemoteDesktopState>().inner(),
            );
            // The initial window keeps today's setup: chrome, first responder, focus and the
            // macOS file drop destination. Every later window runs the same function on creation.
            match app.get_webview_window(window_registry::PRIMARY_WINDOW_LABEL) {
                Some(window) => configure_app_window(&window)?,
                None => tracing::warn!(
                    "main window is missing during setup; it gets no window chrome or file drops"
                ),
            }
            // The main window starts hidden; the frontend reveals it on first meaningful paint and
            // this deadline reveals it regardless.
            spawn_main_window_reveal_deadline(app.handle().clone());
            // Blocking (Linux probes the session bus), so it runs here on the main thread. A
            // platform without a tray reports `supported: false` through `cmd_tray_status`.
            let tray_status = crate::tray::install(app.handle());
            tracing::info!(?tray_status, "Tray initialized");
            if !demo_mode && crate::ipc::window::multi_window_enabled() {
                let restore_app = app.handle().clone();
                tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
                    match crate::ipc::window::restore_saved_windows(&restore_app).await {
                        Ok(restored) if !restored.is_empty() => {
                            tracing::info!(?restored, "Restored secondary windows");
                        }
                        Ok(_) => {}
                        Err(error) => tracing::warn!(?error, "Could not restore secondary windows"),
                    }
                }));
            }
            #[cfg(target_os = "macos")]
            install_macos_engine_raise_monitor(app);
            #[cfg(all(target_os = "macos", feature = "native-terminal"))]
            install_macos_terminal_focus_monitor(app)?;
            #[cfg(all(target_os = "macos", feature = "native-terminal"))]
            if !demo_mode {
                install_macos_terminal_scroll_monitor(app, Arc::clone(&scroll_daemon_client))?;
            }
            #[cfg(all(target_os = "windows", feature = "native-terminal"))]
            install_windows_terminal_focus_monitor(app)?;
            let notification_actor = DesktopNotificationActor::start(
                app.handle().clone(),
                (!demo_mode).then(|| app.state::<Arc<DaemonClient>>().inner().clone()),
                Arc::clone(&setup_activations),
            );
            app.manage(notification_actor);
            if !demo_mode {
                ipc::browser_cli::start_browser_cli_server(
                    app.handle().clone(),
                    Arc::clone(&browser_cli_manager),
                )?;
            }
            ipc::native_menu::register_menu_event_forwarder(app.handle());
            crate::browser::download::register_download_event_forwarder(app.handle());
            if !demo_mode {
                ipc::browser_sync::start_sync_loop(
                    app.handle().clone(),
                    Arc::clone(&bridge_daemon_client),
                );
                start_remote_event_bridge(app.handle().clone(), Arc::clone(&bridge_daemon_client));
                // P10/P11: schedule the ambiguous-close and pending-create reapers
                // for the whole app lifetime. Both run their first pass immediately
                // so restart-time leftovers are resolved without waiting a tick.
                tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
                    ipc::terminal::start_cleanup_reaper(cleanup_reaper_client).await;
                }));
                tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
                    ipc::terminal::start_pending_create_reaper(pending_create_reaper_client).await;
                }));
            } else {
                let _ = (
                    bridge_daemon_client,
                    cleanup_reaper_client,
                    pending_create_reaper_client,
                );
                #[cfg(all(target_os = "macos", feature = "native-terminal"))]
                let _ = scroll_daemon_client;
                tracing::info!(
                    "Demo mode active: skipping daemon bridge, reapers, and browser CLI socket"
                );
            }
            // Task 3 (local-split-qa): install the private QA barrier channel on
            // the GUI boot path and settle `fixture-setup` from the real
            // isolated-profile session inventory. No-op without the runner env.
            #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
            {
                // Started first: the watchers wait (bounded) for the channel the
                // call below installs, so no boot ordering can leave them without it.
                // They spawn Tokio tasks, and the setup hook runs outside the runtime.
                tauri::async_runtime::block_on(async {
                    crate::ipc::terminal::start_qa_split_watchers(Arc::clone(
                        &qa_boot_daemon_client,
                    ));
                });
                crate::ipc::qa_barrier::start_gui_boot_channel(
                    app.handle().clone(),
                    qa_boot_daemon_client,
                );
            }
            install_notification_activation_routing(app, Arc::clone(&setup_activations))?;
            crate::worktree::spawn_worktree_rescan_task(
                app.handle().clone(),
                worktree_rescan_registry,
            );
            let watchdog_handle = crate::watchdog::start_watchdog(
                app.handle().clone(),
                crate::watchdog::WatchdogConfig::default(),
            );
            app.manage(watchdog_handle);
            browser_remote_service_setup.set_snapshot_source(Arc::new(
                crate::browser::snapshot_source::TauriBrowserSnapshotSource::new(
                    app.handle().clone(),
                ),
            ));
            let gui_executor = Arc::new(crate::ipc::browser::GuiBrowserCommandExecutor::new(
                app.handle().clone(),
                Arc::clone(&browser_cli_manager),
            ));
            in_process_backend_setup.set_executor(gui_executor);
            if let Some(remote_state) =
                app.try_state::<Arc<crate::remote::state::RemoteGatewayState>>()
            {
                remote_state.set_browser_backend(Arc::clone(&in_process_backend_setup)
                    as Arc<dyn crate::remote::browser_backend::RemoteBrowserBackend>);
            }
            if let Some(remote_mgr) = app.try_state::<Arc<ipc::remote::RemoteGatewayManager>>() {
                remote_mgr.set_browser_backend(Arc::clone(&in_process_backend_setup)
                    as Arc<dyn crate::remote::browser_backend::RemoteBrowserBackend>);
            }
            let mcp_manager = if app
                .try_state::<DemoModeState>()
                .map(|s| s.is_demo())
                .unwrap_or(false)
            {
                crate::mcp::McpManager::new(None, Arc::new(crate::mcp::UnavailableMcpBackend))
            } else {
                let mcp_config_path = crate::ipc::mcp::resolve_gui_mcp_config_path(app.handle());
                let mcp_backend = Arc::new(crate::ipc::mcp::TauriMcpBackend::new(
                    app.handle().clone(),
                    app.state::<Arc<DaemonClient>>().inner().clone(),
                    app.state::<WorkspaceRegistry>().inner().clone(),
                    Arc::clone(&browser_cli_manager),
                ));
                let manager = crate::mcp::McpManager::new(mcp_config_path, mcp_backend);
                let startup = manager.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(error) = startup.start_if_enabled().await {
                        tracing::warn!(%error, "Could not start the MCP server left on");
                    }
                });
                manager
            };
            app.manage(mcp_manager);
            Ok(())
        })
        // Rust-side plugins only. The frontend uses Ferryx's own typed commands,
        // so no broad JavaScript guest capability needs to be granted.
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_process::init())
        // The summon hotkey (`tray::hotkey`) registers through this plugin; without it
        // `cmd_global_hotkey_set` reports `GLOBAL_SHORTCUT_PLUGIN_UNAVAILABLE`.
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        // Restore the main window's size, position, and maximized state from the last run.
        .plugin({
            let window_state = tauri_plugin_window_state::Builder::default()
                .with_filter(|label| {
                    !label.starts_with(crate::ipc::mail_window::MAIL_POPOUT_PREFIX)
                })
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::SIZE
                        | tauri_plugin_window_state::StateFlags::POSITION
                        | tauri_plugin_window_state::StateFlags::MAXIMIZED,
                );
            // The plugin joins the name onto the app config dir; an absolute path replaces it,
            // which keeps an isolated run's window state under FERRYX_DATA_DIR.
            let window_state = match crate::browser::data_paths::window_state_file(
                std::env::var_os("FERRYX_DATA_DIR").as_deref(),
            ) {
                Some(file) => window_state.with_filename(file.to_string_lossy().into_owned()),
                None => window_state,
            };
            window_state.build()
        })
        .manage(
            Arc::new(crate::ipc::browser::ProductionDaemonReclaimTransport::new(
                Arc::clone(&remote_manager),
                Arc::clone(&daemon_client),
            )) as Arc<dyn crate::ipc::browser::DaemonReclaimTransport>,
        )
        .manage(DemoModeState(demo_mode))
        .manage(ipc::remote_localhost_forward::RemoteLocalhostForwardState::new(
            Arc::clone(&daemon_client),
        ))
        .manage(ipc::paired_forward::PairedPortForwards::new(Arc::clone(
            &daemon_client,
        )))
        .manage(daemon_client)
        .manage(remote_manager)
        .manage(workspace_registry)
        .manage(ipc::worktree_disk::WorktreeDiskScans::default())
        .manage(ipc::terminal_grid::TerminalGridStreams::default())
        .manage(ipc::paired_browser::PairedBrowserStreams::default())
        .manage(notification_activations)
        .manage(driver_broker)
        .manage(browser_remote_service)
        .manage(browser_manager)
        .manage(Arc::clone(&in_process_backend)
            as Arc<dyn crate::remote::browser_backend::RemoteBrowserBackend>)
        .manage(in_process_backend)
        .manage(crate::ipc::updater::UpdaterDownloadState::default());
    let builder = builder.manage(window_registry::WindowRegistry::default());
    let builder = builder.manage(window_registry::AttentionNavigationQueue::default());
    #[cfg(not(target_os = "linux"))]
    let builder = builder.manage(AppMenuTable::default());
    let builder = builder.manage(crate::ipc::window::PendingWindowAdoptions::default());
    let builder = builder.manage(crate::ipc::mail_window::PendingMailComposeInit::default());
    let builder = match file_preview_service {
        Some(service) => builder.manage(service),
        None => builder,
    };

    #[cfg(desktop)]
    let builder = if crate::ipc::updater::updater_managed_externally() {
        builder
    } else {
        builder.plugin(tauri_plugin_updater::Builder::new().build())
    };

    #[cfg(feature = "native-terminal")]
    let builder = builder.manage(native_terminal_surface_host);

    let builder = builder.plugin(crate::webview_recovery::remote_desktop_pages());

    #[tauri::command]
    fn cmd_app_is_demo_mode(state: tauri::State<'_, DemoModeState>) -> bool {
        state.is_demo()
    }

    #[tauri::command]
    fn cmd_native_qa_enabled() -> bool {
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        {
            return crate::ipc::qa_barrier::active_channel().is_some();
        }
        #[cfg(not(all(feature = "local-split-qa", feature = "native-terminal")))]
        {
            false
        }
    }
    let product_handler: Box<tauri::ipc::InvokeHandler<R>> = Box::new(tauri::generate_handler![
        cmd_app_is_demo_mode,
        cmd_native_qa_enabled,
        cmd_shortcuts_set_native_table,
        cmd_menu_set_table,
        cmd_window_reveal,
        crate::tray::cmd_tray_status,
        crate::tray::cmd_global_hotkey_set,
        crate::ipc::agent_accounts::cmd_agent_accounts_list,
        crate::ipc::agent_accounts::cmd_agent_accounts_upsert,
        crate::ipc::agent_accounts::cmd_agent_accounts_delete,
        crate::ipc::agent_accounts::cmd_agent_accounts_set_chain,
        crate::ipc::agent_accounts::cmd_agent_accounts_probe_now,
        crate::ipc::agent_accounts::cmd_agent_accounts_toggle,
        crate::ipc::worktree_custody::cmd_worktree_checkpoint_create,
        crate::ipc::worktree_custody::cmd_worktree_checkpoint_list,
        crate::ipc::worktree_custody::cmd_worktree_checkpoint_restore,
        crate::ipc::worktree_custody::cmd_worktree_checkpoint_delete,
        crate::ipc::worktree_custody::cmd_worktree_restore_retired,
        crate::ipc::worktree_custody::cmd_worktree_preview_purge_retired,
        crate::ipc::worktree_custody::cmd_worktree_purge_retired,
        crate::ipc::summary::cmd_summary_dry_run_estimate,
        crate::ipc::summary::cmd_summary_set_enabled,
        crate::ipc::agent_history::cmd_agent_history_index_status,
        crate::ipc::agent_history::cmd_agent_history_index_rebuild,
        crate::ipc::mcp::cmd_mcp_status,
        crate::ipc::mcp::cmd_mcp_set_enabled,
        crate::ipc::mcp::cmd_mcp_rotate_token,
        crate::ipc::mcp::cmd_mcp_get_client_snippets,
        crate::ipc::mcp::cmd_mcp_audit_list,
        crate::ipc::mcp::cmd_mcp_audit_clear,
        crate::attribution::cmd_attribution_why,
        crate::ipc::account::cmd_account_enrollment_status,
        crate::ipc::account::cmd_account_enroll_this_machine,
        crate::ipc::paired_host::paired_host_list,
        crate::ipc::paired_host::paired_host_reachability_list,
        crate::ipc::paired_host::paired_host_platform_list,
        crate::ipc::paired_host::paired_host_route_list,
        crate::ipc::paired_host::paired_host_operation,
        crate::ipc::paired_host::cmd_paired_desktop_workspace_id,
        crate::ipc::paired_host::paired_host_capabilities,
        crate::ipc::paired_host::paired_host_read,
        crate::ipc::paired_host::paired_host_migrate_legacy,
        crate::ipc::paired_host::paired_host_redeem_grant,
        crate::ipc::paired_host::paired_host_reconcile,
        crate::ipc::paired_host::paired_host_adopt_account_session,
        crate::ipc::paired_host::paired_host_client_attach_public_key,
        crate::ipc::paired_host::paired_host_forget,
        crate::ipc::paired_host::paired_host_attach_session,
        crate::ipc::paired_host::cmd_retry_paired_session,
        crate::ipc::paired_host::cmd_paired_load_history,
        crate::ipc::paired_host::cmd_paired_terminal_reattach,
        crate::ipc::paired_forward::cmd_paired_forward_start,
        crate::ipc::paired_forward::cmd_paired_forward_list,
        crate::ipc::paired_forward::cmd_paired_forward_stop,
        crate::cloud_host::cli::cmd_cloud_host_list,
        crate::cloud_host::cli::cmd_cloud_host_providers,
        crate::cloud_host::cli::cmd_cloud_host_set_secret,
        crate::cloud_host::cli::cmd_cloud_host_delete,
        crate::ipc::remote_desktop::cmd_rd_supported,
        crate::ipc::file_preview::cmd_file_preview_open,
        crate::ipc::file_preview::cmd_file_preview_open_child_document,
        crate::ipc::file_preview::cmd_file_preview_open_asset,
        crate::ipc::file_preview::cmd_file_preview_close,
        crate::ipc::file_preview::cmd_file_preview_resolve,
        crate::ipc::file_preview::cmd_file_preview_changed,
        crate::ipc::file_preview::cmd_file_preview_read_slice,
        crate::ipc::file_preview::cmd_file_preview_inspect,
        crate::ipc::file_preview::cmd_file_preview_copy_image,
        crate::ipc::remote_file::cmd_remote_file_fetch,
        crate::ipc::remote_file::cmd_remote_file_preview_open,
        crate::ipc::remote_file::cmd_remote_file_download,
        crate::ipc::remote_file::cmd_remote_file_preview_read_slice,
        crate::ipc::remote_file::cmd_remote_file_preview_inspect,
        crate::ipc::remote_file::cmd_remote_file_preview_open_asset,
        crate::ipc::file_open_with::cmd_file_open_with_apps,
        crate::ipc::file_open_with::cmd_file_open_with,
        crate::ipc::file_open_with::cmd_webview_print,
        crate::ipc::updater::cmd_updater_managed_externally,
        crate::ipc::updater::cmd_distribution_channel,
        crate::ipc::updater::cmd_updater_check,
        crate::ipc::updater::cmd_updater_download,
        crate::ipc::updater::cmd_updater_cancel,
        crate::ipc::updater::cmd_updater_install,
        cmd_switch_debug_log,
        cmd_switch_debug_log_batch,
        cmd_terminal_output_channel,
        cmd_terminal_output_listen,
        cmd_terminal_spawn,
        cmd_terminal_spawn_operation,
        cmd_terminal_spawn_batch,
        cmd_terminal_cell_metrics,
        cmd_terminal_attach,
        cmd_terminal_history_snapshot,
        cmd_terminal_describe,
        cmd_host_boot_time_ms,
        cmd_terminal_get_cwd,
        cmd_terminal_write,
        cmd_terminal_resize,
        cmd_terminal_remote_status,
        cmd_terminal_remote_retry,
        cmd_terminal_retry_pane_restore,
        cmd_terminal_remote_write,
        cmd_terminal_remote_resize,
        cmd_terminal_signal,
        cmd_terminal_input_takeover,
        cmd_terminal_detach,
        cmd_terminal_close,
        cmd_terminal_hibernate,
        cmd_terminal_suspend,
        cmd_terminal_resume,
        cmd_terminal_list,
        cmd_terminal_inventory,
        cmd_terminal_grid_attach,
        cmd_terminal_grid_resize,
        cmd_terminal_grid_detach,
        cmd_paired_browser_attach,
        cmd_paired_browser_send,
        cmd_paired_browser_detach,
        cmd_terminal_preferences,
        cmd_terminal_apply_overrides,
        cmd_terminal_set_appearance,
        cmd_terminal_set_theme_palette,
        cmd_theme_list_environment,
        cmd_theme_set_environment,
        cmd_theme_clear_environment,
        cmd_theme_read_background,
        cmd_platform_get_accent,
        cmd_native_terminal_attach,
        cmd_native_terminal_attach_viewer,
        cmd_native_terminal_detach,
        cmd_native_terminal_close,
        cmd_native_terminal_set_bounds,
        cmd_native_terminal_set_focus,
        cmd_native_terminal_set_preedit,
        cmd_native_terminal_send_input,
        cmd_native_terminal_scroll,
        cmd_native_terminal_scrollbar,
        cmd_native_terminal_set_scrollbar_overlay,
        cmd_native_terminal_set_dom_overlay_input,
        cmd_native_terminal_set_attention_frame,
        cmd_native_terminal_select,
        cmd_native_terminal_cursor,
        cmd_native_terminal_copy_selection,
        cmd_clipboard_write_text,
        cmd_native_terminal_paste,
        cmd_native_terminal_clipboard_content,
        cmd_native_terminal_mouse,
        cmd_native_terminal_search,
        cmd_native_terminal_line_at,
        cmd_native_terminal_context_probe,
        cmd_native_terminal_hyperlink_at,
        cmd_remote_status,
        cmd_remote_enable,
        cmd_remote_disable,
        cmd_remote_devices,
        cmd_remote_device_revoke,
        cmd_remote_device_set_permission,
        cmd_remote_grants,
        cmd_remote_grant_approve,
        cmd_remote_grant_revoke,
        cmd_remote_auto_trust_status,
        cmd_remote_set_auto_trust_disabled,
        cmd_remote_set_active_selection,
        cmd_remote_get_active_selection,
        cmd_remote_set_window_focused,
        cmd_session_mute,
        cmd_project_initial,
        cmd_boot_trace,
        crate::ipc::system_resources::cmd_system_resources,
        crate::ipc::system_resources::cmd_system_processes,
        crate::ipc::system_resources::cmd_system_kill_process,
        crate::ipc::agent_prompt::cmd_agent_prompt_get,
        crate::ipc::agent_prompt::cmd_agent_prompt_answer,
        crate::ipc::agent_prompt::cmd_agent_prompt_resolve_ambiguous,
        crate::ipc::reference_chat::cmd_desktop_reference_chat_identity,
        crate::ipc::reference_chat::cmd_desktop_reference_chat,
        crate::ipc::reference_chat::cmd_desktop_reference_chat_file_stage,
        crate::ipc::reference_chat::cmd_desktop_reference_chat_file_remove,
        cmd_project_register,
        cmd_browser_workspace_ensure,
        cmd_sync_desktop_local_projects,
        cmd_project_catalog,
        cmd_project_close_sessions,
        cmd_project_close_sessions_supported,
        cmd_sync_desktop_sidebar,
        cmd_layout_get,
        cmd_layout_get_current,
        cmd_layout_put,
        cmd_layout_wait,
        cmd_workspace_view_get,
        cmd_workspace_view_put,
        ipc::project_remote::cmd_project_list_remote,
        ipc::project_remote::cmd_project_register_remote,
        ipc::project_remote::cmd_ssh_list_directories,
        cmd_project_unregister,
        cmd_path_reveal,
        ipc::ssh::cmd_ssh_list_hosts,
        ipc::ssh::cmd_ssh_host_resources,
        ipc::ssh::cmd_ssh_host_processes,
        ipc::ssh::cmd_ssh_host_kill_process,
        ipc::ssh::cmd_ssh_sync_tailscale,
        ipc::ssh::cmd_ssh_read_system_config,
        ipc::ssh::cmd_ssh_import_config,
        ipc::ssh::cmd_ssh_update_host,
        ipc::ssh::cmd_ssh_delete_host,
        ipc::ssh::cmd_ssh_test_connection,
        ipc::ssh::cmd_ssh_set_password,
        ipc::ssh::cmd_ssh_clear_password,
        ipc::ssh::cmd_ssh_prepare_integration,
        ipc::ssh::cmd_ssh_remove_integration,
        ipc::ssh::cmd_ssh_install_ferryx_node,
        ipc::ssh::cmd_ssh_helper_update_state,
        ipc::ssh::cmd_ssh_paste_clipboard_image,
        ipc::ssh_tunnel::cmd_ssh_tunnel_list,
        ipc::ssh_tunnel::cmd_ssh_tunnel_start,
        ipc::ssh_tunnel::cmd_ssh_tunnel_stop,
        ipc::ssh_tunnel::cmd_ssh_tunnel_invalidate_host,
        ipc::ssh_tunnel::cmd_ssh_tunnel_specs_reset,
        ipc::ssh_tunnel::cmd_ssh_tunnel_forget_host,
        ipc::ssh_tunnel::cmd_ssh_tunnel_specs_save,
        ipc::remote_localhost_forward::cmd_remote_localhost_forward_open,
        ipc::remote_localhost_forward::cmd_remote_localhost_forward_list,
        ipc::remote_localhost_forward::cmd_remote_localhost_forward_stop,
        ipc::paired_host::cmd_daemon_paste_clipboard_image,
        ipc::paired_host::cmd_paired_file_fetch,
        ipc::paired_host::cmd_paired_session_owner,
        ipc::remote_drop::cmd_remote_upload_dropped_files,
        ipc::remote_drop::cmd_remote_upload_cancel,
        clipboard_image::cmd_local_paste_clipboard_image,
        ipc::ssh::cmd_ssh_list_remote_worktrees,
        ipc::ssh::cmd_ssh_create_remote_worktree,
        ipc::ssh::cmd_ssh_preview_remote_worktree_delete,
        ipc::ssh::cmd_ssh_delete_remote_worktree,
        cmd_project_refs,
        ipc::native_menu::cmd_native_popup_menu,
        ipc::native_menu::cmd_native_terminal_context_menu,
        ipc::native_menu::cmd_native_tab_context_menu,
        ipc::native_menu::cmd_native_new_tab_menu,
        ipc::native_menu::cmd_native_sidebar_context_menu,
        cmd_worktree_list,
        cmd_worktree_list_external,
        cmd_detect_external_worktree_configs,
        cmd_worktree_settings_get,
        cmd_worktree_settings_set,
        cmd_workspace_actions_list,
        cmd_worktree_create,
        cmd_worktree_delete,
        cmd_worktree_delete_destructive,
        cmd_worktree_delete_preview,
        cmd_worktree_status,
        ipc::github_issue::cmd_github_issue_preview,
        ipc::github_issue::cmd_tracker_issue_preview,
        ipc::github_pr::cmd_github_pr_view,
        cmd_worktree_disk_scan_start,
        cmd_worktree_disk_scan_cancel,
        cmd_worktree_disk_scan_result,
        cmd_attention_get_snapshot,
        cmd_attention_observe,
        cmd_attention_action,
        cmd_attention_submit_local,
        cmd_attention_navigation_ready,
        cmd_notification_settings_get,
        cmd_notification_settings_set,
        cmd_notification_get_permission_status,
        cmd_notification_request_permission,
        cmd_notification_probe_delivery,
        cmd_notification_open_system_settings,
        cmd_notification_play_sound,
        cmd_notification_pick_audio,
        cmd_notification_diagnostics,
        crate::ipc::permissions::cmd_permissions_get_platform,
        cmd_permissions_get_status,
        cmd_permissions_open_settings,
        cmd_permissions_request_accessibility,
        crate::ipc::permissions::cmd_permissions_request_screen_recording,
        cmd_session_save,
        cmd_session_load,
        cmd_session_clear,
        crate::ipc::session::cmd_session_claim_closed_windows,
        crate::ipc::session::cmd_session_load_closed_window,
        crate::ipc::session::cmd_session_discard_window,
        crate::ipc::window::cmd_window_new,
        crate::ipc::window::cmd_window_list,
        crate::ipc::window::cmd_window_move_sessions,
        crate::ipc::window::cmd_window_take_pending_adoptions,
        cmd_cli_launcher_status,
        cmd_cli_launcher_install,
        cmd_agents_detect,
        cmd_agent_session_discover,
        cmd_agent_state_reset,
        cmd_agent_acknowledge_outcome,
        ipc::agent_integration::cmd_agent_integration_get,
        ipc::agent_integration::cmd_daemon_supervisor_get,
        ipc::agent_integration::cmd_daemon_supervisor_set,
        ipc::daemon_update::cmd_daemon_update_pending_status,
        ipc::daemon_update::cmd_daemon_restart_previous_terminals,
        ipc::daemon_update::cmd_daemon_supervision_status,
        ipc::diagnostic_bundle::cmd_diagnostics_export,
        ipc::agent_integration::cmd_agent_integration_set,
        ipc::agent_integration::cmd_agent_guard_get,
        ipc::agent_integration::cmd_agent_guard_set,
        ipc::agent_integration::cmd_agent_integration_remove_local,
        ipc::supervisor::cmd_supervisor_snapshot,
        ipc::supervisor::cmd_supervisor_set_paused,
        ipc::supervisor::cmd_supervisor_hand_over,
        ipc::agent_control_settings::cmd_agent_control_get,
        ipc::agent_control_settings::cmd_agent_control_set,
        ipc::agent_control_settings::cmd_agent_control_enable_owner,
        ipc::supervisor::cmd_supervisor_goal,
        ipc::supervisor::cmd_supervisor_bots,
        ipc::supervisor::cmd_supervisor_request,
        ipc::supervisor::cmd_supervisor_adopt_archived,
        ipc::supervisor::cmd_supervisor_adoptable,
        ipc::supervisor::cmd_supervisor_read,
        ipc::mail::cmd_mail_call,
        ipc::mail::cmd_mail_status,
        ipc::mail::cmd_mail_watch,
        ipc::mail::cmd_mail_watch_passive,
        ipc::mail_window::cmd_mail_popout_open,
        ipc::mail_window::cmd_mail_popout_take_init,
        ipc::mail_window::cmd_mail_popout_close,
        ipc::mail::cmd_mail_open_attachment,
        ipc::mail::cmd_mail_save_attachment,
        ipc::supervisor::cmd_lane_lifecycle,
        ipc::supervisor::cmd_hub_cron,
        ipc::supervisor::cmd_supervisor_converse,
        ipc::supervisor_chat::cmd_supervisor_chat,
        ipc::supervisor::cmd_supervisor_transcript_export,
        ipc::supervisor::cmd_supervisor_panel,
        ipc::supervisor::cmd_supervisor_prs,
        ipc::supervisor::cmd_agent_spawn,
        ipc::supervisor::cmd_agent_deliver,
        ipc::supervisor::cmd_agent_control_team,
        ipc::supervisor::cmd_supervisor_setup_status,
        ipc::supervisor::cmd_supervisor_setup_run,
        ipc::supervisor::cmd_supervisor_adopt_all,
        ipc::supervisor::cmd_supervisor_project_memory,
        ipc::supervisor::cmd_supervisor_set_project_memory,
        ipc::supervisor::cmd_session_stop,
        ipc::supervisor::cmd_session_acknowledge,
        ipc::supervisor::cmd_supervisor_answer,
        ipc::supervisor::cmd_supervisor_pause,
        ipc::supervisor::cmd_supervisor_settings,
        ipc::supervisor::cmd_supervisor_action_undo,
        ipc::supervisor::cmd_supervisor_start,
        ipc::supervisor::cmd_supervisor_dispatch,
        cmd_browser_create,
        cmd_browser_open_devtools,
        cmd_browser_inject_element_picker,
        cmd_browser_remove_element_picker,
        cmd_browser_finish_element_pick,
        cmd_browser_pick_element_start,
        cmd_browser_pick_element_cancel,
        cmd_browser_pick_element_finish,
        cmd_browser_pick_element_at_point,
        cmd_browser_external_chrome_list_targets,
        cmd_browser_external_chrome_check_auth_wall,
        ipc::design_feedback::cmd_design_feedback_deliver,
        ipc::agent_history::cmd_agent_history_search,
        ipc::agent_history::cmd_agent_history_read,
        crate::browser::screenshot::cmd_browser_snapshot_capability,
        cmd_browser_navigate,
        cmd_browser_go_back,
        cmd_browser_go_forward,
        cmd_browser_import_cookies,
        cmd_browser_import_installed_cookies,
        cmd_browser_reload,
        cmd_browser_set_bounds,
        cmd_browser_set_visible,
        cmd_browser_get_scroll,
        cmd_browser_set_scroll,
        cmd_browser_set_zoom,
        cmd_browser_set_appearance,
        cmd_browser_focus,
        cmd_browser_focus_app,
        cmd_browser_get_state,
        cmd_browser_capture_thumbnail,
        cmd_browser_capture_still,
        cmd_browser_find,
        cmd_browser_clear_find,
        cmd_browser_media_control,
        cmd_browser_download,
        cmd_browser_download_with_cookies,
        cmd_browser_download_list,
        cmd_browser_download_cancel,
        cmd_browser_get_dialogs,
        cmd_browser_handle_dialog,
        cmd_browser_set_dialog_policy,
        cmd_browser_highlight,
        cmd_browser_automation_snapshot,
        cmd_browser_automation_act,
        crate::ipc::browser_cli::cmd_browser_reader_read,
        crate::ipc::browser::cmd_browser_page_translate,
        crate::browser::adoption::cmd_browser_session_adoption,
        cmd_browser_close,
        cmd_browser_list,
        cmd_browser_set_suspended,
        crate::ipc::browser::cmd_browser_profile_delete_data,
        cmd_browser_engine_status,
        cmd_browser_engine_install,
        cmd_browser_engine_install_bundled,
        cmd_browser_engine_remove,
        crate::ipc::browser_engine::cmd_browser_engine_rollback,
        crate::ipc::browser_engine::cmd_browser_engine_check_update,
        crate::ipc::browser::cmd_browser_engine_offscreen,
        crate::ipc::browser::cmd_browser_engine_draws_chrome,
        crate::ipc::browser_osr::cmd_browser_osr_input,
        crate::ipc::browser_extensions::cmd_browser_extensions_list,
        crate::ipc::browser_extensions::cmd_browser_extensions_open_page,
        crate::ipc::browser_extensions::cmd_browser_extensions_set_enabled,
        crate::ipc::browser_extensions::cmd_browser_extensions_remove,
        crate::ipc::browser_extensions::cmd_browser_extensions_set_pinned,
        crate::ipc::browser_extensions::cmd_browser_engine_paths,
        crate::ipc::browser_parity::cmd_browser_adblock_status,
        crate::ipc::browser_parity::cmd_browser_adblock_set_enabled,
        crate::ipc::browser_parity::cmd_browser_adblock_set_site_exception,
        crate::ipc::browser_parity::cmd_browser_sub_profiles_list,
        crate::ipc::browser_parity::cmd_browser_sub_profiles_create,
        crate::ipc::browser_parity::cmd_browser_sub_profiles_update_note,
        crate::ipc::browser_parity::cmd_browser_sub_profiles_remove,
        crate::ipc::browser_parity::cmd_browser_open_sub_profile_tab,
        crate::ipc::browser_parity::cmd_browser_context_awareness_status,
        crate::ipc::browser_parity::cmd_browser_context_awareness_set_enabled,
        crate::ipc::browser_parity::cmd_browser_context_awareness_search,
        crate::ipc::browser_parity::cmd_browser_channels_list,
        crate::ipc::browser_parity::cmd_browser_channel_set_routing,
        crate::ipc::default_browser::cmd_default_browser_status,
        crate::ipc::default_browser::cmd_default_browser_make_default,
        crate::ipc::default_browser::cmd_default_browser_take_inbound_urls,
        crate::ipc::default_browser::cmd_default_mail_status,
        crate::ipc::default_browser::cmd_default_mail_make_default,
        crate::ipc::default_browser::cmd_browser_detect_sign_in_block,
        crate::ipc::default_browser::cmd_browser_sign_in_handoff_plan,
        crate::ipc::default_browser::cmd_browser_sign_in_auth_session,
        crate::ipc::default_browser::cmd_browser_sign_in_track,
        crate::ipc::browser_vault::cmd_browser_vault_status,
        crate::ipc::browser_vault::cmd_browser_vault_list,
        crate::ipc::browser_vault::cmd_browser_vault_reveal,
        crate::ipc::browser_vault::cmd_browser_vault_update,
        crate::ipc::browser_vault::cmd_browser_vault_delete,
        crate::ipc::browser_vault::cmd_browser_vault_generate,
        crate::ipc::browser_vault::cmd_browser_vault_matches,
        crate::ipc::browser_vault::cmd_browser_vault_fill,
        crate::ipc::browser_vault::cmd_browser_vault_save_pending,
        crate::ipc::browser_vault::cmd_browser_vault_dismiss_pending,
        crate::ipc::browser_login::cmd_browser_login_send,
        crate::ipc::vault_mcp::cmd_vault_mcp_list,
        crate::ipc::vault_mcp::cmd_vault_mcp_set,
        crate::ipc::vault_owner::cmd_vault_owner_op,
        crate::ipc::remote_approval::cmd_vault_remote_approvals_list,
        crate::ipc::remote_approval::cmd_vault_remote_approval_decide,
        cmd_browser_open_external,
        cmd_browser_open_contact_uri,
        cmd_browser_open_external_scheme,
        cmd_browser_dismiss_new_window_offer,
        cmd_browser_decline_native_popup,
        cmd_browser_answer_challenge,
        cmd_browser_remote_reclaim,
        cmd_browser_remote_revoke,
        crate::browser::site_permissions::cmd_browser_permission_decide,
        crate::browser::site_permissions::cmd_browser_permission_pending,
        crate::browser::site_permissions::cmd_browser_media_capture,
        crate::browser::site_permissions::cmd_browser_site_permissions_list,
        crate::browser::site_permissions::cmd_browser_site_permission_revoke,
        ipc::browser_system::cmd_browser_zoom_step,
        ipc::browser_system::cmd_browser_apply_site_zoom,
        ipc::browser_system::cmd_browser_print,
        ipc::browser_system::cmd_browser_save_pdf,
        ipc::browser_system::cmd_browser_drop_paths,
        ipc::browser_system::cmd_browser_set_download_preferences,
        ipc::browser_system::cmd_browser_download_pause,
        ipc::browser_system::cmd_browser_download_to_folder,
        cmd_open_file_path,
        dag_list_runs,
        dag_get_run,
        dag_read_node_artifact,
        dag_watch_project,
        dag_watch_paired_project,
        dag_watch_ssh_project,
        dag_unwatch_project,
        dag_discover_watch_roots,
        ipc::browser_library::cmd_browser_bookmarks_get,
        ipc::browser_registry::cmd_browser_registry_get,
        ipc::browser_registry::cmd_browser_registry_apply,
        ipc::browser_registry::cmd_browser_registry_local_profile_dirs,
        ipc::browser_sync::cmd_browser_sync_status,
        ipc::browser_sync::cmd_browser_sync_devices,
        ipc::browser_sync::cmd_browser_sync_enable,
        ipc::browser_sync::cmd_browser_sync_disable,
        ipc::browser_sync::cmd_browser_sync_recover,
        ipc::browser_sync::cmd_browser_sync_reset_key,
        ipc::browser_sync::cmd_browser_sync_recovery_secret,
        ipc::browser_sync::cmd_browser_sync_now,
        ipc::browser_sync::cmd_browser_sync_remove_device,
        ipc::browser_sync::cmd_browser_sync_remove_machine,
        ipc::browser_sync::cmd_browser_sync_remove_machine_confirm_text,
        ipc::browser_sync::cmd_browser_sync_set_vault_account_sync,
        ipc::browser_sync::cmd_browser_sync_vault_status,
        ipc::browser_sync::cmd_browser_sync_publish_tabs,
        ipc::browser_sync::cmd_browser_sync_publish_settings,
        ipc::browser_sync::cmd_browser_sync_remote_tabs,
        ipc::browser_library::cmd_browser_bookmark_add,
        ipc::browser_library::cmd_browser_bookmark_folder_create,
        ipc::browser_library::cmd_browser_bookmark_update,
        ipc::browser_library::cmd_browser_bookmark_move,
        ipc::browser_library::cmd_browser_bookmark_delete,
        ipc::browser_library::cmd_browser_bookmarks_import,
        ipc::browser_library::cmd_browser_history_list,
        ipc::browser_library::cmd_browser_history_suggest,
        ipc::browser_library::cmd_browser_history_delete,
        ipc::browser_library::cmd_browser_history_clear,
        ipc::browser_library::cmd_browser_history_import,
        ipc::browser_library::cmd_browser_history_migrate_legacy,
        ipc::browser_library::cmd_browser_history_set_enabled,
        ipc::browser_library::cmd_browser_search_suggest,
        // Browser agent consent (app chrome only; guest pages are refused).
        crate::browser::agent::service::cmd_browser_agent_overview,
        crate::browser::agent::service::cmd_browser_agent_resolve,
        crate::browser::agent::service::cmd_browser_agent_revoke,
        crate::browser::agent::service::cmd_browser_agent_reclaim,
        crate::browser::agent::service::cmd_browser_agent_set_settings,
        crate::browser::agent::mcp_registration::cmd_browser_mcp_list,
        crate::browser::agent::mcp_registration::cmd_browser_mcp_set,
        crate::browser::agent::attach::cmd_browser_agent_attach,
        crate::browser::agent::attach::cmd_browser_page_context,
        cmd_browser_import_sources,
        cmd_browser_import_run,
        cmd_browser_import_cancel,
        cmd_browser_import_password_file,
    ]);
    builder.invoke_handler(move |invoke: tauri::ipc::Invoke<R>| {
        crate::ipc::debug::record_webview_invoke(invoke.message.command());
        if invoke.message.command() == "cmd_retry_paired_session" {
            let handler: Box<tauri::ipc::InvokeHandler<R>> = Box::new(tauri::generate_handler![
                crate::ipc::paired_host::cmd_retry_paired_session
            ]);
            return handler(invoke);
        }
        // Feature-gated outside the product list: a cfg attribute inside it would also end the
        // bracketed list that registry readers such as the UI updater tests parse.
        #[cfg(feature = "remote-desktop")]
        if matches!(
            invoke.message.command(),
            "cmd_rd_connect"
                | "cmd_rd_input"
                | "cmd_rd_take_control"
                | "cmd_rd_release_control"
                | "cmd_rd_special_key"
                | "cmd_rd_set_stream_options"
                | "cmd_rd_send_clipboard"
                | "cmd_rd_send_clipboard_image"
                | "cmd_rd_copy_clipboard_image"
                | "cmd_rd_upload_file"
                | "cmd_rd_download_file"
                | "cmd_rd_set_audio_muted"
                | "cmd_rd_request_keyframe"
                | "cmd_rd_set_display_mode"
                | "cmd_rd_disconnect"
                | "cmd_rd_host_state"
                | "cmd_rd_host_set"
                | "cmd_rd_host_kick_agent"
                | "cmd_rd_host_resolve_handoff"
                | "cmd_rd_host_mic_driver"
                | "cmd_rd_host_respond"
                | "cmd_rd_stats"
                | "cmd_rd_display_refresh"
                | "cmd_rd_set_options"
                | "cmd_rd_set_audio"
                | "cmd_rd_list_audio_devices"
                | "cmd_rd_set_audio_device"
                | "cmd_rd_set_mic"
                | "cmd_rd_list_mic_devices"
                | "cmd_rd_set_mic_device"
                | "cmd_rd_wake_on_lan"
                | "cmd_rd_clipboard_send"
                | "cmd_rd_surface_attach"
                | "cmd_rd_surface_update_bounds"
                | "cmd_rd_surface_detach"
                | "cmd_rd_set_input_capture"
                | "cmd_rd_read_local_clipboard"
                | "cmd_rd_write_local_clipboard"
        ) {
            let handler: Box<tauri::ipc::InvokeHandler<R>> = Box::new(tauri::generate_handler![
                crate::ipc::remote_desktop::commands::cmd_rd_connect,
                crate::ipc::remote_desktop::commands::cmd_rd_input,
                crate::ipc::remote_desktop::commands::cmd_rd_take_control,
                crate::ipc::remote_desktop::commands::cmd_rd_release_control,
                crate::ipc::remote_desktop::commands::cmd_rd_special_key,
                crate::ipc::remote_desktop::commands::cmd_rd_set_stream_options,
                crate::ipc::remote_desktop::commands::cmd_rd_send_clipboard,
                crate::ipc::remote_desktop::commands::cmd_rd_send_clipboard_image,
                crate::ipc::remote_desktop::commands::cmd_rd_copy_clipboard_image,
                crate::ipc::remote_desktop::commands::cmd_rd_upload_file,
                crate::ipc::remote_desktop::commands::cmd_rd_download_file,
                crate::ipc::remote_desktop::commands::cmd_rd_set_audio_muted,
                crate::ipc::remote_desktop::commands::cmd_rd_request_keyframe,
                crate::ipc::remote_desktop::commands::cmd_rd_set_display_mode,
                crate::ipc::remote_desktop::commands::cmd_rd_disconnect,
                crate::ipc::remote_desktop::commands::cmd_rd_stats,
                crate::ipc::remote_desktop::commands::cmd_rd_display_refresh,
                crate::ipc::remote_desktop::commands::cmd_rd_set_options,
                crate::ipc::remote_desktop::commands::cmd_rd_set_audio,
                crate::ipc::remote_desktop::commands::cmd_rd_list_audio_devices,
                crate::ipc::remote_desktop::commands::cmd_rd_set_audio_device,
                crate::ipc::remote_desktop::commands::cmd_rd_set_mic,
                crate::ipc::remote_desktop::commands::cmd_rd_list_mic_devices,
                crate::ipc::remote_desktop::commands::cmd_rd_set_mic_device,
                crate::ipc::remote_desktop::commands::cmd_rd_wake_on_lan,
                crate::ipc::remote_desktop::commands::cmd_rd_clipboard_send,
                crate::ipc::remote_desktop::commands::cmd_rd_surface_attach,
                crate::ipc::remote_desktop::commands::cmd_rd_surface_update_bounds,
                crate::ipc::remote_desktop::commands::cmd_rd_surface_detach,
                crate::ipc::remote_desktop::commands::cmd_rd_set_input_capture,
                crate::ipc::remote_desktop::commands::cmd_rd_read_local_clipboard,
                crate::ipc::remote_desktop::commands::cmd_rd_write_local_clipboard,
                crate::ipc::remote_desktop_host::cmd_rd_host_state,
                crate::ipc::remote_desktop_host::cmd_rd_host_set,
                crate::ipc::remote_desktop_host::cmd_rd_host_kick_agent,
                crate::ipc::remote_desktop_host::cmd_rd_host_resolve_handoff,
                crate::ipc::remote_desktop_host::cmd_rd_host_mic_driver,
                crate::ipc::remote_desktop_host::cmd_rd_host_respond,
            ]);
            return handler(invoke);
        }
        if matches!(
            invoke.message.command(),
            "cmd_voice_call_status"
                | "cmd_voice_call_transcribe"
                | "cmd_voice_call_speak"
                | "cmd_voice_call_key_state"
                | "cmd_voice_call_set_key"
                | "cmd_voice_stt_local_status"
                | "cmd_voice_stt_set_settings"
                | "cmd_voice_stt_request_apple_permission"
                | "cmd_voice_stt_download_whisper_model"
                | "cmd_voice_stt_remove_whisper_model"
                | "cmd_voice_live_capabilities"
                | "cmd_voice_live_key_states"
                | "cmd_voice_live_set_provider_key"
                | "cmd_voice_live_set_settings"
                | "cmd_voice_live_start"
                | "cmd_voice_live_stop"
        ) {
            let handler: Box<tauri::ipc::InvokeHandler<R>> = Box::new(tauri::generate_handler![
                crate::ipc::voice_call::cmd_voice_call_status,
                crate::ipc::voice_call::cmd_voice_call_key_state,
                crate::ipc::voice_call::cmd_voice_call_set_key,
                crate::ipc::voice_call::cmd_voice_call_transcribe,
                crate::ipc::voice_call::cmd_voice_call_speak,
                crate::ipc::voice_call::cmd_voice_stt_local_status,
                crate::ipc::voice_call::cmd_voice_stt_set_settings,
                crate::ipc::voice_call::cmd_voice_stt_request_apple_permission,
                crate::ipc::voice_call::cmd_voice_stt_download_whisper_model,
                crate::ipc::voice_call::cmd_voice_stt_remove_whisper_model,
                crate::ipc::voice_call::cmd_voice_live_capabilities,
                crate::ipc::voice_call::cmd_voice_live_key_states,
                crate::ipc::voice_call::cmd_voice_live_set_provider_key,
                crate::ipc::voice_call::cmd_voice_live_set_settings,
                crate::ipc::voice_call::cmd_voice_live_start,
                crate::ipc::voice_call::cmd_voice_live_stop,
            ]);
            return handler(invoke);
        }
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        if invoke.message.command() == "cmd_qa_native_binding_persisted" {
            let handler: Box<tauri::ipc::InvokeHandler<R>> = Box::new(tauri::generate_handler![
                crate::ipc::qa_barrier::cmd_qa_native_binding_persisted
            ]);
            return handler(invoke);
        }
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        if invoke.message.command() == "cmd_qa_native_recovery_snapshot" {
            let handler: Box<tauri::ipc::InvokeHandler<R>> = Box::new(tauri::generate_handler![
                crate::ipc::qa_barrier::cmd_qa_native_recovery_snapshot
            ]);
            return handler(invoke);
        }
        #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
        if invoke.message.command() == "cmd_qa_native_recovery_event" {
            let handler: Box<tauri::ipc::InvokeHandler<R>> = Box::new(tauri::generate_handler![
                crate::ipc::qa_barrier::cmd_qa_native_recovery_event
            ]);
            return handler(invoke);
        }
        product_handler(invoke)
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::daemon::client::DaemonClient;
    use crate::remote::auth::DevicePermission;
    use std::ffi::OsString;
    // The crate-level import is desktop-gated, but these daemon tests need the type on a
    // headless build too.
    use std::sync::Arc;
    use tokio::sync::Mutex;

    static FERRYX_DATA_DIR_LOCK: Mutex<()> = Mutex::const_new(());

    #[test]
    fn only_the_held_palette_chord_is_dropped() {
        assert!(macos_drops_repeat("menu_command_palette", true));
        assert!(!macos_drops_repeat("menu_command_palette", false));
        assert!(!macos_drops_repeat("menu_next_tab", true));
    }

    /// The predicate chain the macOS key monitor ran before todo 18, in its original order.
    #[cfg(target_os = "macos")]
    fn legacy_monitor_action(
        flags: objc2_app_kit::NSEventModifierFlags,
        chars: Option<&str>,
        key_code: u16,
    ) -> Option<(&'static str, Option<u8>)> {
        if is_unshifted_cmd_w(flags, chars, key_code) {
            return Some(("menu_close_tab", None));
        }
        if let Some(digit) = unshifted_cmd_digit(flags, chars, key_code) {
            return Some(("menu_select_worktree", Some(digit)));
        }
        if let Some(digit) = ctrl_digit(flags, chars, key_code) {
            return Some(("menu_select_tab", Some(digit)));
        }
        if let Some(next) = is_ctrl_tab(flags, key_code) {
            return Some((
                if next {
                    "menu_next_tab"
                } else {
                    "menu_prev_tab"
                },
                None,
            ));
        }
        // Cmd+Shift+] / [ step to the adjacent tab directly instead of opening the switcher.
        if let Some(next) = is_cmd_shift_bracket(flags, key_code) {
            return Some((
                if next {
                    "menu_cycle_next_tab"
                } else {
                    "menu_cycle_prev_tab"
                },
                None,
            ));
        }
        if is_unshifted_cmd_key(flags, key_code, ANSI_KEY_CODE_T) {
            return Some(("menu_new_terminal_tab", None));
        }
        if let Some(down) = is_cmd_d_split(flags, key_code) {
            return Some((
                if down {
                    "menu_split_down"
                } else {
                    "menu_split_right"
                },
                None,
            ));
        }
        for (code, event) in [
            (ANSI_KEY_CODE_K, "menu_command_palette"),
            (ANSI_KEY_CODE_B, "menu_toggle_sidebar"),
            (ANSI_KEY_CODE_COMMA, "menu_open_settings"),
        ] {
            if is_unshifted_cmd_key(flags, key_code, code) {
                return Some((event, None));
            }
        }
        // Cmd+Ctrl+1..5 selects an activity mode; it joined the default table after todo 18
        // (57f27c13d, cbee5e48c), so the legacy chain gains the same predicate in table order.
        if flags.contains(objc2_app_kit::NSEventModifierFlags::Command) {
            let ctrl_only = flags.difference(objc2_app_kit::NSEventModifierFlags::Command);
            if let Some(digit) =
                ctrl_digit(ctrl_only, chars, key_code).filter(|digit| (1..=5).contains(digit))
            {
                return Some(("menu_select_activity_mode", Some(digit)));
            }
        }
        None
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn default_table_matches_legacy_predicates() {
        use objc2_app_kit::NSEventModifierFlags as Flags;
        let modifiers = [
            Flags::Command,
            Flags::Control,
            Flags::Option,
            Flags::Shift,
            Flags::CapsLock,
        ];
        let characters: [Option<&str>; 8] = [
            None,
            Some("w"),
            Some("W"),
            Some("1"),
            Some("5"),
            Some("9"),
            Some("0"),
            Some("t"),
        ];
        for bits in 0u32..(1 << modifiers.len()) {
            let flags = modifiers
                .iter()
                .enumerate()
                .filter(|(index, _)| bits & (1 << index) != 0)
                .fold(Flags::empty(), |acc, (_, flag)| acc | *flag);
            for key_code in 0u16..128 {
                for chars in characters {
                    assert_eq!(
                        browser::bridge::keys::monitor_action_in(
                            None,
                            &macos_monitor_chords(flags, chars, key_code),
                        ),
                        legacy_monitor_action(flags, chars, key_code),
                        "flags={:#x} key_code={key_code} chars={chars:?}",
                        flags.bits()
                    );
                }
            }
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn rebound_close_tab_is_intercepted_on_new_chord_only() {
        use browser::bridge::keys::{monitor_action_in, NativeBinding, NativeOverrides};
        use objc2_app_kit::NSEventModifierFlags as Flags;
        let table: NativeOverrides = [(
            "tab.close".to_string(),
            Some(
                NativeBinding {
                    key: "q".to_string(),
                    primary: true,
                    control: false,
                    alt: false,
                    shift: true,
                }
                .into(),
            ),
        )]
        .into_iter()
        .collect();
        let q = 12;
        // Cmd+W now reaches the webview/PTY; Cmd+Shift+Q closes the tab.
        assert_eq!(
            monitor_action_in(
                Some(&table),
                &macos_monitor_chords(Flags::Command, Some("w"), ANSI_KEY_CODE_W)
            ),
            None
        );
        assert_eq!(
            monitor_action_in(
                Some(&table),
                &macos_monitor_chords(Flags::Command | Flags::Shift, Some("q"), q)
            ),
            Some(("menu_close_tab", None))
        );
        assert_eq!(
            monitor_action_in(
                Some(&table),
                &macos_monitor_chords(Flags::Command, Some("q"), q)
            ),
            None
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn control_release_fires_once_on_the_down_to_up_transition() {
        let was_down = std::cell::Cell::new(false);
        // Shift alone, then Control down, Shift added and removed while Control is held.
        assert_eq!(macos_control_release(&was_down, false), None);
        assert_eq!(macos_control_release(&was_down, true), None);
        assert_eq!(macos_control_release(&was_down, true), None);
        assert_eq!(
            macos_control_release(&was_down, false),
            Some("control-released")
        );
        // A later FlagsChanged without Control (Shift released) does not commit again.
        assert_eq!(macos_control_release(&was_down, false), None);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn unbound_action_is_not_intercepted() {
        use browser::bridge::keys::{monitor_action_in, NativeOverrides};
        use objc2_app_kit::NSEventModifierFlags as Flags;
        let table: NativeOverrides = [("terminal.splitRight".to_string(), None)]
            .into_iter()
            .collect();
        assert_eq!(
            monitor_action_in(
                Some(&table),
                &macos_monitor_chords(Flags::Command, Some("d"), ANSI_KEY_CODE_D)
            ),
            None
        );
        assert_eq!(
            monitor_action_in(
                Some(&table),
                &macos_monitor_chords(Flags::Command | Flags::Shift, Some("d"), ANSI_KEY_CODE_D)
            ),
            Some(("menu_split_down", None))
        );
    }

    struct RestoreFerryxDataDir(Option<OsString>);

    impl Drop for RestoreFerryxDataDir {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => std::env::set_var("FERRYX_DATA_DIR", value),
                None => std::env::remove_var("FERRYX_DATA_DIR"),
            }
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn ctrl_digit_matches_top_row_digits() {
        use objc2_app_kit::NSEventModifierFlags;

        for (digit, key_code) in [
            (1u8, ANSI_KEY_CODE_1),
            (5u8, ANSI_KEY_CODE_5),
            (9u8, ANSI_KEY_CODE_9),
        ] {
            let label = digit.to_string();
            assert_eq!(
                ctrl_digit(
                    NSEventModifierFlags::Control,
                    Some(label.as_str()),
                    key_code,
                ),
                Some(digit),
                "Ctrl+{digit} must map to tab index {digit}"
            );
        }

        assert_eq!(
            ctrl_digit(
                NSEventModifierFlags::Control | NSEventModifierFlags::Shift,
                Some("1"),
                ANSI_KEY_CODE_1,
            ),
            None,
        );
        assert_eq!(
            ctrl_digit(
                NSEventModifierFlags::Control | NSEventModifierFlags::Command,
                Some("1"),
                ANSI_KEY_CODE_1,
            ),
            None,
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn tab_navigation_and_split_predicates_work() {
        use objc2_app_kit::NSEventModifierFlags;

        assert_eq!(
            is_ctrl_tab(NSEventModifierFlags::Control, ANSI_KEY_CODE_TAB),
            Some(true)
        );
        assert_eq!(
            is_ctrl_tab(
                NSEventModifierFlags::Control | NSEventModifierFlags::Shift,
                ANSI_KEY_CODE_TAB
            ),
            Some(false)
        );

        assert_eq!(
            is_cmd_shift_bracket(
                NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
                ANSI_KEY_CODE_RIGHT_BRACKET
            ),
            Some(true)
        );
        assert_eq!(
            is_cmd_shift_bracket(
                NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
                ANSI_KEY_CODE_LEFT_BRACKET
            ),
            Some(false)
        );

        assert_eq!(
            is_cmd_d_split(NSEventModifierFlags::Command, ANSI_KEY_CODE_D),
            Some(false)
        );
        assert_eq!(
            is_cmd_d_split(
                NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
                ANSI_KEY_CODE_D
            ),
            Some(true)
        );

        assert!(is_unshifted_cmd_key(
            NSEventModifierFlags::Command,
            ANSI_KEY_CODE_T,
            ANSI_KEY_CODE_T
        ));
        assert!(is_unshifted_cmd_key(
            NSEventModifierFlags::Command,
            ANSI_KEY_CODE_K,
            ANSI_KEY_CODE_K
        ));
        assert!(is_unshifted_cmd_key(
            NSEventModifierFlags::Command,
            ANSI_KEY_CODE_B,
            ANSI_KEY_CODE_B
        ));
        assert!(is_unshifted_cmd_key(
            NSEventModifierFlags::Command,
            ANSI_KEY_CODE_COMMA,
            ANSI_KEY_CODE_COMMA
        ));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn cmd_digit_is_claimed_for_worktree_selection() {
        use objc2_app_kit::NSEventModifierFlags;

        // The standard macOS Window menu claims Cmd+1..9, so AppKit swallows the
        // keystroke before the webview sees a keydown. The local monitor must
        // recognize it and hand it to the frontend instead.
        for (digit, key_code) in [
            (1u8, ANSI_KEY_CODE_1),
            (5u8, ANSI_KEY_CODE_5),
            (9u8, ANSI_KEY_CODE_9),
        ] {
            let label = digit.to_string();
            assert_eq!(
                unshifted_cmd_digit(
                    NSEventModifierFlags::Command,
                    Some(label.as_str()),
                    key_code,
                ),
                Some(digit),
                "Cmd+{digit} must map to worktree index {digit}"
            );
        }

        // Rejected: any extra modifier, or a non-digit key.
        assert_eq!(
            unshifted_cmd_digit(
                NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
                Some("1"),
                ANSI_KEY_CODE_1,
            ),
            None,
        );
        assert_eq!(
            unshifted_cmd_digit(NSEventModifierFlags::Command, Some("w"), ANSI_KEY_CODE_W),
            None,
        );
        // Rejected: no Command modifier at all (plain "1" typed into a terminal).
        assert_eq!(
            unshifted_cmd_digit(NSEventModifierFlags::empty(), Some("1"), ANSI_KEY_CODE_1),
            None,
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn test_macos_cmd_w_shortcut_predicate_boundaries() {
        use objc2_app_kit::NSEventModifierFlags;

        // Accepted: unshifted Cmd+W (lowercase or uppercase)
        assert!(is_unshifted_cmd_w(
            NSEventModifierFlags::Command,
            Some("w"),
            ANSI_KEY_CODE_W
        ));
        assert!(is_unshifted_cmd_w(
            NSEventModifierFlags::Command,
            Some("W"),
            ANSI_KEY_CODE_W
        ));
        assert!(is_unshifted_cmd_w(
            NSEventModifierFlags::Command | NSEventModifierFlags::CapsLock,
            Some("w"),
            ANSI_KEY_CODE_W
        ));
        assert!(is_unshifted_cmd_w(
            NSEventModifierFlags::Command | NSEventModifierFlags::CapsLock,
            Some("W"),
            ANSI_KEY_CODE_W
        ));

        // Rejected: Cmd+Shift+W (Close Window shortcut)
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
            Some("w"),
            ANSI_KEY_CODE_W
        ));
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
            Some("W"),
            ANSI_KEY_CODE_W
        ));
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Command
                | NSEventModifierFlags::Shift
                | NSEventModifierFlags::CapsLock,
            Some("w"),
            ANSI_KEY_CODE_W
        ));

        // Rejected: Ctrl or Option variants
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Command | NSEventModifierFlags::Control,
            Some("w"),
            ANSI_KEY_CODE_W
        ));
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Command | NSEventModifierFlags::Option,
            Some("w"),
            ANSI_KEY_CODE_W
        ));
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Command
                | NSEventModifierFlags::Shift
                | NSEventModifierFlags::Option
                | NSEventModifierFlags::Control,
            Some("w"),
            ANSI_KEY_CODE_W
        ));
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Control,
            Some("w"),
            ANSI_KEY_CODE_W
        ));
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Option,
            Some("w"),
            ANSI_KEY_CODE_W
        ));

        // Rejected: No Command modifier (plain 'w', Shift+W)
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::empty(),
            Some("w"),
            ANSI_KEY_CODE_W
        ));
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Shift,
            Some("w"),
            ANSI_KEY_CODE_W
        ));
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Shift,
            Some("W"),
            ANSI_KEY_CODE_W
        ));

        // Rejected: Other keys with Command (Cmd+T, Cmd+Q, Cmd+B, etc.) with key code 0
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Command,
            Some("t"),
            0
        ));
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Command,
            Some("q"),
            0
        ));
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Command,
            Some("b"),
            0
        ));
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Command,
            Some(""),
            0
        ));

        // Keycode fallback tests:
        // Accepted: key code 13 with None or CJK/Korean characters ("ㅈ" on 2-Set Korean keyboard)
        assert!(is_unshifted_cmd_w(
            NSEventModifierFlags::Command,
            None,
            ANSI_KEY_CODE_W
        ));
        assert!(is_unshifted_cmd_w(
            NSEventModifierFlags::Command,
            Some("ㅈ"),
            ANSI_KEY_CODE_W
        ));
        assert!(is_unshifted_cmd_w(
            NSEventModifierFlags::Command,
            Some("w"),
            ANSI_KEY_CODE_W
        ));
        assert!(is_unshifted_cmd_w(
            NSEventModifierFlags::Command | NSEventModifierFlags::CapsLock,
            None,
            ANSI_KEY_CODE_W
        ));

        // Rejected: key code 13 with Shift, Option, or Control
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
            None,
            ANSI_KEY_CODE_W
        ));
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Command | NSEventModifierFlags::Option,
            None,
            ANSI_KEY_CODE_W
        ));
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Command | NSEventModifierFlags::Control,
            None,
            ANSI_KEY_CODE_W
        ));
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::empty(),
            None,
            ANSI_KEY_CODE_W
        ));

        // Rejected: other keycodes without 'w' char (e.g. key code 0 / 'a', or Korean char with wrong key code)
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Command,
            Some("a"),
            0
        ));
        assert!(!is_unshifted_cmd_w(
            NSEventModifierFlags::Command,
            Some("ㅈ"),
            0
        ));
        assert!(!is_unshifted_cmd_w(NSEventModifierFlags::Command, None, 0));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn test_macos_cmd_c_shortcut_predicate_boundaries() {
        use objc2_app_kit::NSEventModifierFlags;

        // Accepted: unshifted Cmd+C (lowercase or uppercase, with or without caps lock)
        assert!(is_unshifted_cmd_c(
            NSEventModifierFlags::Command,
            Some("c"),
            ANSI_KEY_CODE_C
        ));
        assert!(is_unshifted_cmd_c(
            NSEventModifierFlags::Command,
            Some("C"),
            ANSI_KEY_CODE_C
        ));
        assert!(is_unshifted_cmd_c(
            NSEventModifierFlags::Command | NSEventModifierFlags::CapsLock,
            Some("c"),
            ANSI_KEY_CODE_C
        ));
        assert!(is_unshifted_cmd_c(
            NSEventModifierFlags::Command | NSEventModifierFlags::CapsLock,
            Some("C"),
            ANSI_KEY_CODE_C
        ));

        // Rejected: Cmd+Shift+C
        assert!(!is_unshifted_cmd_c(
            NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
            Some("c"),
            ANSI_KEY_CODE_C
        ));
        assert!(!is_unshifted_cmd_c(
            NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
            Some("C"),
            ANSI_KEY_CODE_C
        ));

        // Rejected: Cmd+V
        assert!(!is_unshifted_cmd_c(
            NSEventModifierFlags::Command,
            Some("v"),
            ANSI_KEY_CODE_V
        ));

        // Rejected: plain c (no Command modifier)
        assert!(!is_unshifted_cmd_c(
            NSEventModifierFlags::empty(),
            Some("c"),
            ANSI_KEY_CODE_C
        ));

        // Rejected: Ctrl+C
        assert!(!is_unshifted_cmd_c(
            NSEventModifierFlags::Control,
            Some("c"),
            ANSI_KEY_CODE_C
        ));
        assert!(!is_unshifted_cmd_c(
            NSEventModifierFlags::Command | NSEventModifierFlags::Control,
            Some("c"),
            ANSI_KEY_CODE_C
        ));

        // Keycode fallback tests:
        // Accepted: key code 8 with None or Korean character ("ㅊ" on 2-Set Korean keyboard)
        assert!(is_unshifted_cmd_c(
            NSEventModifierFlags::Command,
            None,
            ANSI_KEY_CODE_C
        ));
        assert!(is_unshifted_cmd_c(
            NSEventModifierFlags::Command,
            Some("ㅊ"),
            ANSI_KEY_CODE_C
        ));

        // Rejected: other keycode without 'c' char
        assert!(!is_unshifted_cmd_c(
            NSEventModifierFlags::Command,
            Some("a"),
            0
        ));
        assert!(!is_unshifted_cmd_c(
            NSEventModifierFlags::Command,
            Some("ㅊ"),
            0
        ));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn korean_cmd_v_multiple_keydowns_emit_only_once_until_keyup() {
        use objc2_app_kit::{NSEventModifierFlags, NSEventType};

        let mut latch = NativeTerminalPasteLatch::new();

        // 1. First physical Cmd+V KeyDown (Korean IME produces first event with isARepeat=false)
        let action1 = latch.handle_event(
            NSEventType::KeyDown,
            NSEventModifierFlags::Command,
            Some("ㅍ"),
            ANSI_KEY_CODE_V,
            true,
        );
        assert_eq!(action1, NativeTerminalPasteAction::EmitAndConsume);

        // 2. Second duplicate KeyDown during the same physical gesture (also isARepeat=false from AppKit/IME)
        let action2 = latch.handle_event(
            NSEventType::KeyDown,
            NSEventModifierFlags::Command,
            Some("v"),
            ANSI_KEY_CODE_V,
            true,
        );
        assert_eq!(
            action2,
            NativeTerminalPasteAction::ConsumeOnly,
            "Duplicate KeyDown within same Cmd+V gesture must be consumed without emit"
        );

        // 3. Third duplicate KeyDown during the same physical gesture
        let action3 = latch.handle_event(
            NSEventType::KeyDown,
            NSEventModifierFlags::Command,
            None,
            ANSI_KEY_CODE_V,
            true,
        );
        assert_eq!(action3, NativeTerminalPasteAction::ConsumeOnly);

        let unrelated_key_up = latch.handle_event(
            NSEventType::KeyUp,
            NSEventModifierFlags::Command,
            Some("a"),
            0,
            true,
        );
        assert_eq!(unrelated_key_up, NativeTerminalPasteAction::PassThrough);
        assert!(latch.is_latched());

        // 4. KeyUp for 'V' re-arms the latch
        let action_up = latch.handle_event(
            NSEventType::KeyUp,
            NSEventModifierFlags::empty(),
            Some("v"),
            ANSI_KEY_CODE_V,
            true,
        );
        assert_eq!(action_up, NativeTerminalPasteAction::PassThrough);

        // 5. Subsequent Cmd+V KeyDown in a new gesture emits again
        let action4 = latch.handle_event(
            NSEventType::KeyDown,
            NSEventModifierFlags::Command,
            Some("ㅍ"),
            ANSI_KEY_CODE_V,
            true,
        );
        assert_eq!(action4, NativeTerminalPasteAction::EmitAndConsume);

        let command_up = latch.handle_event(
            NSEventType::FlagsChanged,
            NSEventModifierFlags::empty(),
            None,
            0,
            true,
        );
        assert_eq!(command_up, NativeTerminalPasteAction::PassThrough);
        assert!(!latch.is_latched());

        // 6. When terminal is not focused, Cmd+V passes through unchanged
        let mut unfocused_latch = NativeTerminalPasteLatch::new();
        let action_unfocused = unfocused_latch.handle_event(
            NSEventType::KeyDown,
            NSEventModifierFlags::Command,
            Some("v"),
            ANSI_KEY_CODE_V,
            false,
        );
        assert_eq!(action_unfocused, NativeTerminalPasteAction::PassThrough);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn modifier_events_never_read_key_characters() {
        use objc2_app_kit::NSEventType;

        assert!(native_key_event_has_characters(NSEventType::KeyDown));
        assert!(native_key_event_has_characters(NSEventType::KeyUp));
        assert!(!native_key_event_has_characters(NSEventType::FlagsChanged));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn macos_cmd_v_uses_physical_keycode_under_korean_input() {
        use objc2_app_kit::{NSEventModifierFlags, NSEventType};

        assert!(is_unshifted_cmd_v(
            NSEventModifierFlags::Command,
            Some("ㅍ"),
            ANSI_KEY_CODE_V,
        ));
        assert!(is_unshifted_cmd_v(
            NSEventModifierFlags::Command,
            None,
            ANSI_KEY_CODE_V,
        ));
        assert!(!is_unshifted_cmd_v(
            NSEventModifierFlags::Command | NSEventModifierFlags::Control,
            Some("ㅍ"),
            ANSI_KEY_CODE_V,
        ));
        assert!(!is_unshifted_cmd_v(
            NSEventModifierFlags::Control,
            Some("v"),
            ANSI_KEY_CODE_V,
        ));

        let mut latch = NativeTerminalPasteLatch::new();
        assert_eq!(
            latch.handle_event(
                NSEventType::KeyDown,
                NSEventModifierFlags::Command,
                Some("ㅍ"),
                ANSI_KEY_CODE_V,
                true,
            ),
            NativeTerminalPasteAction::EmitAndConsume,
        );

        let mut unfocused_latch = NativeTerminalPasteLatch::new();
        assert_eq!(
            unfocused_latch.handle_event(
                NSEventType::KeyDown,
                NSEventModifierFlags::Command,
                Some("ㅍ"),
                ANSI_KEY_CODE_V,
                false,
            ),
            NativeTerminalPasteAction::PassThrough,
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn app_remote_state_persists_pairing_but_starts_off() {
        let _lock = FERRYX_DATA_DIR_LOCK.lock().await;
        let _restore = RestoreFerryxDataDir(std::env::var_os("FERRYX_DATA_DIR"));
        let dir = tempfile::TempDir::new().expect("tempdir");
        std::env::set_var("FERRYX_DATA_DIR", dir.path());

        let config_path = dir.path().join("remote-config.json");
        let auth_path = dir.path().join("remote-auth.json");

        // Use the real relay protocol locally so persistence coverage never depends on the
        // production service.
        let relay_state = ferryx_relay::relay_server::RelayState::new_with_key_store(
            vec![],
            dir.path().join("relay-keys.json"),
        )
        .expect("relay state");
        let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("relay listener");
        let relay_url = format!("http://{}", relay_listener.local_addr().unwrap());
        let relay_task = tokio::spawn(async move {
            axum::serve(
                relay_listener,
                ferryx_relay::relay_server::relay_router(relay_state)
                    .into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .expect("serve relay");
        });

        let socket_path = dir.path().join("daemon1.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind 1");
        let server = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
            Some(config_path.clone()),
            Some(auth_path.clone()),
        ));
        assert_eq!(
            server.remote_state().config.read().mode,
            remote::RemoteNetworkMode::Off
        );
        server
            .configure_gateway(remote::RemoteGatewayConfig {
                mode: remote::RemoteNetworkMode::Relay,
                port: 0,
                relay_url: Some(relay_url.clone()),
                ..Default::default()
            })
            .await
            .expect("configure relay");
        let server_clone = Arc::clone(&server);
        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let s = Arc::clone(&server_clone);
                tokio::spawn(async move {
                    s.handle_client(stream).await;
                });
            }
        });

        let client = Arc::new(DaemonClient::new_with_socket(socket_path));
        let code = server
            .remote_state()
            .auth_manager
            .issue_mirror_test_grant(DevicePermission::Control);
        let status = client.remote_get_status().await.expect("configured status");
        assert_eq!(status.mode, remote::RemoteNetworkMode::Relay);
        assert!(status.is_running);
        let devices = client.remote_list_devices().await.expect("list devices");
        assert_eq!(devices.len(), 0);
        let (_, paired_device) = server
            .remote_state()
            .auth_manager
            .exchange_pairing_code(&code, "Phone")
            .expect("pair");
        server_task.abort();

        let socket_path2 = dir.path().join("daemon2.sock");
        let listener2 = tokio::net::UnixListener::bind(&socket_path2).expect("bind 2");
        let server2 = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
            Some(config_path),
            Some(auth_path),
        ));
        let server_clone2 = Arc::clone(&server2);
        let server_task2 = tokio::spawn(async move {
            while let Ok((stream, _)) = listener2.accept().await {
                let s = Arc::clone(&server_clone2);
                tokio::spawn(async move {
                    s.handle_client(stream).await;
                });
            }
        });

        let client2 = Arc::new(DaemonClient::new_with_socket(socket_path2));
        let status = client2.remote_get_status().await.expect("status");
        // Construction restores configuration and paired devices, but does not
        // start a listener; daemon startup owns listener restoration.
        assert_eq!(status.mode, remote::RemoteNetworkMode::Relay);
        assert!(!status.is_running);
        assert!(status.bound_address.is_none());
        assert_eq!(
            server2.remote_state().config.read().relay_url,
            Some(relay_url)
        );
        let devices = client2
            .remote_list_devices()
            .await
            .expect("persisted devices");
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, paired_device.id);
        server_task2.abort();
        relay_task.abort();
    }
}

#[cfg(any(feature = "desktop", test))]
const DISPLAY_REFRESH_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(120);

#[cfg(any(feature = "desktop", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisplayRefreshPoll {
    Ready,
    SleepUntil(std::time::Instant),
    Cancelled,
}

/// Per-window trailing debounce coalescer for `WindowEvent::Moved`/`Resized`/`ScaleFactorChanged`.
/// Rapid 120 Hz drags update an in-place deadline under a short mutex without spawning blocking
/// tasks or bouncing through `run_on_main_thread` until the window settles.
#[cfg(any(feature = "desktop", test))]
struct DisplayRefreshCoalescer {
    debounce: std::time::Duration,
    pending: parking_lot::Mutex<std::collections::HashMap<String, std::time::Instant>>,
}

#[cfg(any(feature = "desktop", test))]
impl DisplayRefreshCoalescer {
    fn new(debounce: std::time::Duration) -> Self {
        Self {
            debounce,
            pending: parking_lot::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Records a move/resize event at `now`. Returns `Some(deadline)` only when no trailing timer
    /// is currently armed for `label` (caller should spawn one timer); returns `None` when an
    /// existing timer's deadline was pushed forward in-place.
    fn schedule(&self, label: &str, now: std::time::Instant) -> Option<std::time::Instant> {
        let deadline = now + self.debounce;
        let mut pending = self.pending.lock();
        if let Some(existing) = pending.get_mut(label) {
            *existing = deadline;
            None
        } else {
            pending.insert(label.to_owned(), deadline);
            Some(deadline)
        }
    }

    /// Checks whether the trailing debounce deadline for `label` has elapsed at `now`.
    fn poll_ready(&self, label: &str, now: std::time::Instant) -> DisplayRefreshPoll {
        let mut pending = self.pending.lock();
        let Some(&deadline) = pending.get(label) else {
            return DisplayRefreshPoll::Cancelled;
        };
        if now >= deadline {
            pending.remove(label);
            DisplayRefreshPoll::Ready
        } else {
            DisplayRefreshPoll::SleepUntil(deadline)
        }
    }

    fn cancel(&self, label: &str) {
        self.pending.lock().remove(label);
    }
}

#[cfg(feature = "desktop")]
fn global_display_refresh_coalescer() -> &'static DisplayRefreshCoalescer {
    static COALESCER: std::sync::OnceLock<DisplayRefreshCoalescer> = std::sync::OnceLock::new();
    COALESCER.get_or_init(|| DisplayRefreshCoalescer::new(DISPLAY_REFRESH_DEBOUNCE))
}

/// Coalesces per-window refresh-rate re-queries with a trailing debounce and runs the native
/// display query directly on the main thread once the move/resize settles (zero blocking-pool
/// bounces during 120 Hz drags).
#[cfg(feature = "desktop")]
fn requery_display_refresh<R: tauri::Runtime>(window: &tauri::Window<R>) {
    let label = window.label().to_owned();
    let Some(first_deadline) =
        global_display_refresh_coalescer().schedule(&label, std::time::Instant::now())
    else {
        return;
    };
    let window = window.clone();
    tauri::async_runtime::spawn(async move {
        let mut next_deadline = first_deadline;
        loop {
            let remaining = next_deadline.saturating_duration_since(std::time::Instant::now());
            if !remaining.is_zero() {
                tokio::time::sleep(remaining).await;
            }
            match global_display_refresh_coalescer().poll_ready(&label, std::time::Instant::now()) {
                DisplayRefreshPoll::Cancelled => return,
                DisplayRefreshPoll::SleepUntil(later) => next_deadline = later,
                DisplayRefreshPoll::Ready => break,
            }
        }
        let query_window = window.clone();
        if let Err(error) = window.run_on_main_thread(move || {
            let info = crate::ipc::display_refresh::query_window_refresh_rate(&query_window);
            if let Some(change) = crate::ipc::display_refresh::global_refresh_hub()
                .observe(query_window.label(), info)
            {
                if let Err(error) = query_window.emit("rd-display-refresh-changed", change) {
                    tracing::debug!(%error, "display refresh event failed");
                }
            }
        }) {
            tracing::debug!(%error, "display refresh main-thread dispatch failed");
        }
    });
}

#[cfg(feature = "desktop")]
fn cancel_display_refresh_requery(label: &str) {
    global_display_refresh_coalescer().cancel(label);
}

#[cfg(test)]
mod display_refresh_coalescer_tests {
    use super::{DisplayRefreshCoalescer, DisplayRefreshPoll, DISPLAY_REFRESH_DEBOUNCE};
    use std::time::{Duration, Instant};

    #[test]
    fn coalesces_120hz_drag_burst_into_single_trailing_dispatch() {
        let coalescer = DisplayRefreshCoalescer::new(DISPLAY_REFRESH_DEBOUNCE);
        let start = Instant::now();
        let mut spawned = 0usize;
        // 2 seconds at 120 Hz = 240 rapid move/resize events.
        for i in 0..240u64 {
            let at = start + Duration::from_micros(i * 8_333);
            if coalescer.schedule("main", at).is_some() {
                spawned += 1;
            }
        }
        assert_eq!(
            spawned, 1,
            "240 rapid events must arm only 1 trailing timer"
        );

        let last_event = start + Duration::from_micros(239 * 8_333);
        // Before trailing debounce elapses, timer must keep sleeping.
        match coalescer.poll_ready("main", last_event + Duration::from_millis(50)) {
            DisplayRefreshPoll::SleepUntil(until) => {
                assert_eq!(until, last_event + DISPLAY_REFRESH_DEBOUNCE);
            }
            other => panic!("expected SleepUntil, got {other:?}"),
        }
        // Once settled, dispatches exactly once and clears pending state.
        assert_eq!(
            coalescer.poll_ready("main", last_event + DISPLAY_REFRESH_DEBOUNCE),
            DisplayRefreshPoll::Ready
        );
        assert_eq!(
            coalescer.poll_ready("main", last_event + DISPLAY_REFRESH_DEBOUNCE),
            DisplayRefreshPoll::Cancelled
        );
    }

    #[test]
    fn isolates_windows_and_cancels_on_destroy() {
        let coalescer = DisplayRefreshCoalescer::new(DISPLAY_REFRESH_DEBOUNCE);
        let now = Instant::now();
        assert!(coalescer.schedule("win-1", now).is_some());
        assert!(coalescer.schedule("win-2", now).is_some());
        coalescer.cancel("win-1");
        assert_eq!(
            coalescer.poll_ready("win-1", now + DISPLAY_REFRESH_DEBOUNCE),
            DisplayRefreshPoll::Cancelled
        );
        assert_eq!(
            coalescer.poll_ready("win-2", now + DISPLAY_REFRESH_DEBOUNCE),
            DisplayRefreshPoll::Ready
        );
    }
}

/// Ends the JavaScript dialog sheets on `window`, answering their pages with Cancel. A user
/// or `close()` close drops tauri's native window before `Destroyed` (tauri-runtime-wry
/// `on_window_close`), so `ns_window()` answers only up to `CloseRequested`: both hooks call
/// this. The NSWindow is asked for only while a sheet is open (the mock runtime has none).
#[cfg(feature = "desktop")]
#[cfg(target_os = "macos")]
fn end_macos_dialog_sheets<R: tauri::Runtime>(window: &tauri::Window<R>) {
    if crate::browser::macos_dialogs::any_sheet_open() {
        if let Ok(ns_window) = window.ns_window() {
            crate::browser::macos_dialogs::forget_window(ns_window as usize);
        }
    }
}

#[cfg(feature = "desktop")]
/// Window-destroy hook. Closing a window releases only GUI-side resources; it never stops,
/// unloads or signals the daemon, which owns every PTY (pinned by `quit_path_tests`).
fn handle_window_destroyed<R: tauri::Runtime>(window: &tauri::Window<R>) {
    cancel_display_refresh_requery(window.label());
    #[cfg(feature = "remote-desktop")]
    crate::rd_input_capture::unregister_window(window);
    #[cfg(target_os = "macos")]
    evict_macos_window_number_cache(window.label());
    #[cfg(target_os = "macos")]
    end_macos_dialog_sheets(window);
    // Sessions are never killed by closing a window (plan 3.6): ownership is released and the
    // remaining window is told so it can adopt them as background tabs.
    handle_app_window_destroyed(window);
    // R6: a destroyed window must never leave preview capabilities
    // (retained descriptors, capability URLs) behind.
    if let Some(service) = window
        .app_handle()
        .try_state::<Arc<crate::ipc::file_preview::FilePreviewService>>()
    {
        service.close_window(window.label());
    }
    // R6: the Linux overlay store is keyed by window label, so a
    // destroyed window must drop its overlay (and every webview it
    // holds) or the entry survives for the process lifetime. A
    // label that never had an overlay is a no-op, not a failure.
    #[cfg(target_os = "linux")]
    if let Err(error) =
        crate::browser::linux::implementation::remove_overlay_for_window(window.label())
    {
        tracing::warn!(
            "Failed to remove browser overlay for window {}: {}",
            window.label(),
            error
        );
    }
}

/// Event telling the remaining window that a closed window's sessions are now unowned and should
/// be adopted as background tabs. Payload: [`WindowSessionsOrphanedPayload`].
#[cfg(feature = "desktop")]
pub const WINDOW_SESSIONS_ORPHANED_EVENT: &str = "window_sessions_orphaned";

#[cfg(feature = "desktop")]
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowSessionsOrphanedPayload {
    /// Label of the window that closed.
    pub label: String,
    /// Backend session ids the closed window owned, possibly none. They stay alive in the daemon.
    pub session_ids: Vec<String>,
}

/// The app window that adopts a closed window's sessions: the focused window, else the primary,
/// else any other app window, never the closing one.
#[cfg(feature = "desktop")]
fn adopting_window<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    closing_label: &str,
) -> Option<tauri::Window<R>> {
    let not_closing = |window: &tauri::Window<R>| window.label() != closing_label;
    window_registry::focused_window(app)
        .filter(not_closing)
        .or_else(|| window_registry::primary_window(app).filter(not_closing))
        .or_else(|| {
            let mut others: Vec<(String, tauri::Window<R>)> = app
                .windows()
                .into_iter()
                .filter(|(label, _)| {
                    label != closing_label && window_registry::is_app_window_label(label)
                })
                .collect();
            others.sort_by(|a, b| a.0.cmp(&b.0));
            others.into_iter().next().map(|(_, window)| window)
        })
}

/// Closing an app window never kills its sessions (plan 3.6): ownership is released and the
/// remaining window is told which sessions it should adopt. With no window left (the last window
/// closed, i.e. app quit) there is nobody to tell and the daemon keeps the sessions as today.
#[cfg(feature = "desktop")]
fn handle_app_window_destroyed<R: tauri::Runtime>(window: &tauri::Window<R>) {
    let label = window.label();
    if !window_registry::is_app_window_label(label) {
        return;
    }
    crate::ipc::window::note_window_destroyed(window);
    let app = window.app_handle();
    // Drop the closed window's frame targets only. Sessions it presented keep running and keep
    // rendering in every other window that shows them.
    #[cfg(feature = "native-terminal")]
    if let Some(surfaces) = app.try_state::<NativeTerminalSurfaceHostState>() {
        surfaces.forget_window_viewers(label);
    }
    let Some(registry) = app.try_state::<window_registry::WindowRegistry>() else {
        return;
    };
    let session_ids = registry.forget_window(label);
    // A secondary window's file may still hold panes that own no session yet (restoring, asleep).
    if session_ids.is_empty() && label == window_registry::PRIMARY_WINDOW_LABEL {
        return;
    }
    let Some(target) = adopting_window(app, label) else {
        return;
    };
    // Before the event: only the told window takes the file, until it closes itself.
    crate::ipc::session::assign_window_session(label, target.label());
    let payload = WindowSessionsOrphanedPayload {
        label: label.to_string(),
        session_ids,
    };
    if let Err(error) = app.emit_to(target.label(), WINDOW_SESSIONS_ORPHANED_EVENT, payload) {
        tracing::warn!(%error, from = label, "Could not hand orphaned sessions to a window");
    }
}

#[cfg(all(test, feature = "desktop"))]
mod window_lifecycle_tests {
    use super::*;
    use tauri::Listener;

    type MockWindow = tauri::WebviewWindow<tauri::test::MockRuntime>;

    fn two_windows() -> (tauri::App<tauri::test::MockRuntime>, MockWindow, MockWindow) {
        let app = tauri::test::mock_app();
        app.manage(window_registry::WindowRegistry::default());
        let main = tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
            .build()
            .expect("main window");
        let secondary =
            tauri::WebviewWindowBuilder::new(&app, "ws-test", tauri::WebviewUrl::default())
                .build()
                .expect("secondary window");
        (app, main, secondary)
    }

    fn record(window: &MockWindow) -> std::sync::mpsc::Receiver<String> {
        let (sender, receiver) = std::sync::mpsc::channel();
        window.listen(WINDOW_SESSIONS_ORPHANED_EVENT, move |event| {
            let _ = sender.send(event.payload().to_owned());
        });
        receiver
    }

    #[test]
    fn closing_a_secondary_window_hands_its_sessions_to_the_primary() {
        let (app, main, secondary) = two_windows();
        let registry = app.state::<window_registry::WindowRegistry>();
        registry.set_owner("s-2", "ws-test");
        registry.set_owner("s-1", "ws-test");
        registry.set_owner("s-main", "main");
        let main_events = record(&main);
        let secondary_events = record(&secondary);

        handle_window_destroyed(&secondary.as_ref().window());

        let payload: serde_json::Value = serde_json::from_str(
            &main_events
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("primary window is told to adopt the sessions"),
        )
        .expect("json payload");
        assert_eq!(
            payload,
            serde_json::json!({ "label": "ws-test", "sessionIds": ["s-1", "s-2"] })
        );
        assert!(
            secondary_events.try_recv().is_err(),
            "the closing window is not a target"
        );
        assert_eq!(registry.owner("s-1"), None);
        assert_eq!(registry.owner("s-main").as_deref(), Some("main"));
    }

    #[test]
    fn closing_a_window_without_sessions_still_hands_over_a_secondary_windows_file() {
        let (_app, main, secondary) = two_windows();
        let main_events = record(&main);
        let secondary_events = record(&secondary);
        handle_window_destroyed(&main.as_ref().window());
        assert!(secondary_events.try_recv().is_err());

        handle_window_destroyed(&secondary.as_ref().window());
        let payload: serde_json::Value = serde_json::from_str(
            &main_events
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("primary window is told to take over the file"),
        )
        .expect("json payload");
        assert_eq!(
            payload,
            serde_json::json!({ "label": "ws-test", "sessionIds": [] })
        );
    }
}

#[cfg(all(test, feature = "desktop"))]
mod reveal_main_window_tests {
    use super::*;

    fn app_with_main_window() -> tauri::App<tauri::test::MockRuntime> {
        let app = tauri::test::mock_app();
        tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
            .build()
            .expect("main window");
        app
    }

    #[test]
    fn reveal_main_window_shows_the_window_once_for_startup() {
        let app = app_with_main_window();
        assert!(!crate::tray::main_window_revealed(app.handle()));

        // First paint reveals and sets the latch; the deadline and a duplicate call are no-ops.
        assert!(reveal_main_window(
            app.handle(),
            MainWindowRevealReason::FirstPaint
        ));
        assert!(crate::tray::main_window_revealed(app.handle()));
        assert!(!reveal_main_window(
            app.handle(),
            MainWindowRevealReason::Deadline
        ));
        assert!(!reveal_main_window(
            app.handle(),
            MainWindowRevealReason::FirstPaint
        ));
    }

    #[test]
    fn reveal_main_window_deadline_defers_to_an_earlier_summon() {
        let app = app_with_main_window();
        // The tray or the summon hotkey revealed the window before startup finished.
        assert!(crate::tray::mark_main_window_revealed(app.handle()));
        assert!(!reveal_main_window(
            app.handle(),
            MainWindowRevealReason::Deadline
        ));
        // A notification click is a user action and still brings the window forward.
        assert!(reveal_main_window(
            app.handle(),
            MainWindowRevealReason::NotificationActivation
        ));
    }

    #[test]
    fn reveal_main_window_without_a_main_window_keeps_the_latch_open() {
        let app = tauri::test::mock_app();
        assert!(!reveal_main_window(
            app.handle(),
            MainWindowRevealReason::Deadline
        ));
        assert!(!crate::tray::main_window_revealed(app.handle()));
    }

    #[test]
    fn reveal_main_window_finds_a_window_that_hosts_browser_children() {
        let app = tauri::test::mock_app();
        let main = tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
            .build()
            .expect("main window");
        main.as_ref()
            .window()
            .add_child(
                tauri::WebviewBuilder::new("browser-test", tauri::WebviewUrl::default()),
                tauri::LogicalPosition::new(0.0, 0.0),
                tauri::LogicalSize::new(400.0, 300.0),
            )
            .expect("browser child");
        // A browser pane makes "main" a multi-webview window, which a webview-window lookup misses.
        assert!(app.get_webview_window("main").is_none());
        assert!(reveal_main_window(
            app.handle(),
            MainWindowRevealReason::Deadline
        ));
    }

    #[test]
    fn reveal_main_window_command_ignores_secondary_windows() {
        let app = app_with_main_window();
        let secondary =
            tauri::WebviewWindowBuilder::new(&app, "ws-test", tauri::WebviewUrl::default())
                .build()
                .expect("secondary window");
        assert!(!cmd_window_reveal(secondary.as_ref().window()));
        assert!(!crate::tray::main_window_revealed(app.handle()));
        let main = app.get_window("main").expect("main window");
        assert!(cmd_window_reveal(main.clone()));
        assert!(!cmd_window_reveal(main));
    }

    #[test]
    fn menu_accelerators_leave_bare_control_letters_to_the_terminal() {
        assert!(accelerator_claims_terminal_control_letter("Ctrl+R"));
        assert!(!accelerator_claims_terminal_control_letter("Super+R"));
        assert!(!accelerator_claims_terminal_control_letter("Ctrl+Shift+R"));
        assert!(!accelerator_claims_terminal_control_letter("Ctrl+Tab"));
        assert!(!accelerator_claims_terminal_control_letter("Ctrl+1"));
    }
}

#[cfg(feature = "desktop")]
/// App run-loop hook. Quitting the GUI stops only the GUI's own watchdog; it never stops,
/// unloads or signals the daemon, which owns every PTY (pinned by `quit_path_tests`).
fn handle_run_event<R: tauri::Runtime>(app_handle: &tauri::AppHandle<R>, event: &tauri::RunEvent) {
    // macOS hands http(s) links to the running app (Ferryx as the default browser) as an
    // Apple Event instead of argv, both on a cold launch and while it runs.
    #[cfg(target_os = "macos")]
    if let tauri::RunEvent::Opened { urls } = event {
        for url in urls {
            crate::ipc::default_browser::deliver_inbound_url(app_handle, url.as_str());
        }
    }
    if let tauri::RunEvent::Exit = event {
        crate::browser::agent::runtime::release_authority_sync();
        if let Some(forwards) =
            app_handle.try_state::<crate::ipc::paired_forward::PairedPortForwards>()
        {
            let _ = forwards.stop_all();
        }
        if let Some(watchdog) = app_handle.try_state::<crate::watchdog::WatchdogHandle>() {
            watchdog.stop();
        }
    }
}

#[cfg(feature = "desktop")]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    run_with_options(GuiRunOptions { demo: false });
}

#[cfg(feature = "desktop")]
pub fn run_with_options(options: GuiRunOptions) {
    crate::daemon::client::ensure_server_lifecycle_registered();
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::INFO)
        .try_init();

    // Before any webview exists: WebView2's folder override would put every browser profile in
    // one folder (browser::data_paths).
    #[cfg(target_os = "windows")]
    crate::browser::data_paths::adopt_webview2_folder_override();

    // Generated by tauri-build's CodegenContext in build.rs. generate_context! wrote its
    // OUT_DIR cache files during macro expansion, after the compile start time Cargo records,
    // so the next build of the crate always saw them as changed and rebuilt ferryx_lib.
    let context = tauri::tauri_build_context!();
    // An isolated run (FERRYX_DATA_DIR) or an adopted WebView2 folder override builds the main
    // window itself in setup, with its webview data in that folder; a normal run keeps the
    // config-created window and its data folder.
    let context = {
        let mut context = context;
        if crate::browser::data_paths::shared_webview_dir(
            std::env::var_os("FERRYX_DATA_DIR").as_deref(),
        )
        .is_some()
        {
            defer_main_window(&mut context);
        }
        context
    };
    #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
    let qa_profile = match (
        std::env::var("FERRYX_QA_BARRIER_DIR"),
        std::env::var("FERRYX_QA_RUN_ID"),
    ) {
        (Ok(barriers), Ok(run_id)) => Some(
            qa_primary_window_profile(&barriers, &run_id)
                .expect("QA GUI launch requires a valid isolated profile"),
        ),
        (Err(std::env::VarError::NotPresent), Err(std::env::VarError::NotPresent)) => None,
        _ => panic!("QA GUI launch requires both barrier directory and run id"),
    };
    #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
    let context = {
        let mut context = context;
        if let Some(profile) = qa_profile.as_deref() {
            configure_qa_primary_window(&mut context, profile)
                .expect("QA GUI config must contain the main window");
        }
        context
    };
    // Tauri otherwise builds a default runtime with one worker per core on first use. `set` must
    // come before anything touches `tauri::async_runtime` (it panics once a runtime exists), and
    // the runtime must never be dropped: like Tauri's own static default it lives for the process,
    // since dropping a runtime waits for every blocking task still running (dialogs, git).
    let runtime: &'static tokio::runtime::Runtime = Box::leak(Box::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(runtime_worker_threads())
            .max_blocking_threads(RUNTIME_MAX_BLOCKING_THREADS)
            .thread_keep_alive(RUNTIME_BLOCKING_KEEP_ALIVE)
            .enable_all()
            .build()
            .expect("error while building the app's async runtime"),
    ));
    tauri::async_runtime::set(runtime.handle().clone());
    create_app_with_options(tauri::Builder::default(), options)
        .build(context)
        .expect("error while building tauri application")
        .run(|app_handle, event| handle_run_event(app_handle, &event));
}

#[cfg(test)]
mod demo_mode_tests {
    use super::{DemoModeState, GuiRunOptions};

    #[test]
    fn gui_run_options_defaults_to_non_demo() {
        assert!(!GuiRunOptions::default().demo);
    }

    #[test]
    fn demo_mode_state_reports_configured_flag() {
        assert!(!DemoModeState::default().is_demo());
        assert!(!DemoModeState(false).is_demo());
        assert!(DemoModeState(true).is_demo());
    }
}

/// Todo 7 regression pin: quitting the app or destroying its window never sends a request to
/// the daemon (in particular no `DaemonRequest::Shutdown`). A fake daemon on a private socket is
/// managed as the app's daemon client, exactly as `create_app` manages the real one; it records
/// every request it receives on any connection. After the handler runs, a control Ping through
/// the same client proves the fake daemon is reachable, so an empty pre-ping log is meaningful.
#[cfg(all(test, unix, feature = "desktop"))]
mod quit_path_tests {
    use super::*;
    use crate::daemon::protocol::{DaemonRequest, DaemonResponse, DAEMON_PROTOCOL_VERSION};
    use std::sync::Mutex;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    struct FakeDaemon {
        requests: Arc<Mutex<Vec<DaemonRequest>>>,
        connections: Arc<std::sync::atomic::AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
        _dir: tempfile::TempDir,
        socket_path: std::path::PathBuf,
    }

    fn reply_for(request: &DaemonRequest) -> DaemonResponse {
        match request {
            DaemonRequest::Handshake { .. } => DaemonResponse::HandshakeOk {
                version: DAEMON_PROTOCOL_VERSION,
                pid: 4242,
                epoch: 1,
                binary_path: None,
                binary_mtime_ms: None,
                daemon_version: None,
                capabilities: Vec::new(),
                admission_time_unix_ms: None,
            },
            _ => DaemonResponse::Pong,
        }
    }

    fn start_fake_daemon() -> FakeDaemon {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("bind fake daemon");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (log, count) = (Arc::clone(&requests), Arc::clone(&connections));
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        if let Ok(request) = serde_json::from_str::<DaemonRequest>(line.trim()) {
                            let mut reply =
                                serde_json::to_string(&reply_for(&request)).expect("encode reply");
                            reply.push('\n');
                            log.lock().unwrap().push(request);
                            if write_half.write_all(reply.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                        line.clear();
                    }
                });
            }
        });
        FakeDaemon {
            requests,
            connections,
            task,
            _dir: dir,
            socket_path,
        }
    }

    impl FakeDaemon {
        fn snapshot(&self) -> (usize, Vec<DaemonRequest>) {
            (
                self.connections.load(std::sync::atomic::Ordering::SeqCst),
                self.requests.lock().unwrap().clone(),
            )
        }

        /// Positive control: the same managed client reaches this fake daemon, and the log
        /// after the ping holds the ping's own handshake and nothing that ends the daemon.
        async fn assert_reachable_and_never_shut_down(&self, client: &DaemonClient) {
            client
                .ping()
                .await
                .expect("fake daemon answers the control ping");
            let (_, requests) = self.snapshot();
            assert!(
                requests.iter().any(|r| matches!(r, DaemonRequest::Ping)),
                "control ping must reach the fake daemon: {requests:?}"
            );
            assert!(
                !requests
                    .iter()
                    .any(|r| matches!(r, DaemonRequest::Shutdown)),
                "the GUI must never ask the daemon to shut down: {requests:?}"
            );
        }
    }

    fn mock_app_with_daemon(
        fake: &FakeDaemon,
    ) -> (tauri::App<tauri::test::MockRuntime>, Arc<DaemonClient>) {
        let client = Arc::new(DaemonClient::new_with_socket(fake.socket_path.clone()));
        let app = tauri::test::mock_builder()
            .manage(Arc::clone(&client))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        (app, client)
    }

    #[tokio::test]
    async fn app_exit_sends_no_request_to_the_daemon() {
        let fake = start_fake_daemon();
        let (app, client) = mock_app_with_daemon(&fake);
        let reports = tempfile::tempdir().expect("watchdog report dir");
        let watchdog = crate::watchdog::start_watchdog(
            app.handle().clone(),
            crate::watchdog::WatchdogConfig {
                custom_report_dir: Some(reports.path().to_path_buf()),
                ..Default::default()
            },
        );
        app.manage(watchdog);

        handle_run_event(app.handle(), &tauri::RunEvent::Exit);

        // The handler did run: the GUI watchdog it owns is stopped.
        assert!(app.state::<crate::watchdog::WatchdogHandle>().is_stopped());
        // And it touched nothing of the daemon's: no connection, no request.
        let (connections, requests) = fake.snapshot();
        assert_eq!(connections, 0, "exit must not connect to the daemon");
        assert!(
            requests.is_empty(),
            "exit must not send daemon requests: {requests:?}"
        );
        fake.assert_reachable_and_never_shut_down(&client).await;
        fake.task.abort();
    }

    #[tokio::test]
    async fn window_destroy_sends_no_request_to_the_daemon() {
        let fake = start_fake_daemon();
        let (app, client) = mock_app_with_daemon(&fake);
        let main = tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
            .build()
            .expect("main window");

        handle_window_destroyed(&main.as_ref().window());
        handle_run_event(app.handle(), &tauri::RunEvent::Exit);

        let (connections, requests) = fake.snapshot();
        assert_eq!(
            connections, 0,
            "window destroy must not connect to the daemon"
        );
        assert!(
            requests.is_empty(),
            "window destroy must not send daemon requests: {requests:?}"
        );
        fake.assert_reachable_and_never_shut_down(&client).await;
        fake.task.abort();
    }
}
