//! Cross-platform desktop tray icon.
//!
//! The tray shows one attention count, and that count has exactly one source:
//! `DesktopNotificationActor` (`src/notification/actor.rs`), which feeds the macOS
//! Dock badge and calls [`apply_attention_count`] from the same sequential applier. There is no
//! second attention-count IPC.
//!
//! The menu is deliberately small: Show/Hide Ferryx, a disabled attention label
//! (`"Ferryx"` at 0, `"Ferryx (N)"` above), and Quit. Platform details live in the
//! per-OS modules:
//! - `macos`: monochrome template icon with the count as menu-bar title text.
//! - `windows`: tooltip plus a numeric overlay badge drawn into the tray bitmap.
//! - `linux`: StatusNotifier/AppIndicator, probed before any indicator is created, so a
//!   session without an indicator host (stock GNOME without the extension) reports
//!   `LINUX_INDICATOR_UNAVAILABLE` instead of panicking inside `libappindicator`.
//!
//! [`install`] builds the tray once; it is called from app setup, and the commands here are
//! registered in `lib.rs`, both by the startup wiring (Todo 40). Until then
//! [`set_attention_count`] records the count and reports `TRAY_NOT_INITIALIZED`.

pub mod hotkey;
#[cfg(any(target_os = "linux", test))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "windows", test))]
mod windows;

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::image::Image;
use tauri::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Manager, Runtime};

use ferryx_foundation::ipc_error::IpcError;

pub const TRAY_ID: &str = "ferryx.tray";
pub const MAIN_WINDOW_LABEL: &str = "main";
const MENU_TOGGLE_ID: &str = "ferryx.tray.toggle";
const MENU_ATTENTION_ID: &str = "ferryx.tray.attention";
const MENU_MIC_ID: &str = "ferryx.tray.microphone";
const MENU_QUIT_ID: &str = "ferryx.tray.quit";

/// The tray has not been built yet (startup wiring has not run, or runs later).
pub const REASON_NOT_INITIALIZED: &str = "TRAY_NOT_INITIALIZED";
/// Linux session without a loadable AppIndicator library or a StatusNotifier host.
pub const REASON_LINUX_INDICATOR_UNAVAILABLE: &str = "LINUX_INDICATOR_UNAVAILABLE";
/// The app bundle carries no default window icon to put in the tray.
pub const REASON_ICON_MISSING: &str = "TRAY_ICON_MISSING";
/// The platform refused to create the tray icon.
pub const REASON_INIT_FAILED: &str = "TRAY_INIT_FAILED";
/// The tray exists but the last count update did not reach it.
pub const REASON_UPDATE_FAILED: &str = "TRAY_UPDATE_FAILED";

/// What the tray can show right now, and the count it was last given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrayStatus {
    pub supported: bool,
    pub reason: Option<String>,
    pub count: u32,
}

impl TrayStatus {
    pub fn available(count: u32) -> Self {
        Self {
            supported: true,
            reason: None,
            count,
        }
    }

    pub fn unavailable(reason: &str, count: u32) -> Self {
        Self {
            supported: false,
            reason: Some(reason.to_string()),
            count,
        }
    }
}

/// Attention label used by the tray menu entry and the Windows tooltip.
pub fn attention_label(count: u32) -> String {
    if count == 0 {
        "Ferryx".to_string()
    } else {
        format!("Ferryx ({count})")
    }
}

/// "Microphone in use by <guests>" while remote desktop guests talk into this host's virtual
/// microphone; the tooltip and a menu line show it.
pub fn microphone_label(guests: &[String]) -> Option<String> {
    (!guests.is_empty()).then(|| format!("Microphone in use by {}", guests.join(", ")))
}

/// Everything the tray shows, pushed as one unit so a count update never erases the
/// microphone line and the other way round.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TrayView {
    count: u32,
    mic_guests: Vec<String>,
}

/// OS objects of a built tray. All are cheap handles that marshal to the main thread.
struct TrayHandles<R: Runtime> {
    tray: TrayIcon<R>,
    menu: Menu<R>,
    attention_item: MenuItem<R>,
    /// In the menu only while a guest talks into the microphone.
    mic_item: MenuItem<R>,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    base_icon: Image<'static>,
}

// Manual impl: `#[derive(Clone)]` would add an `R: Clone` bound that `Runtime` does not
// imply, and `handles.clone()` would then silently clone the reference instead.
impl<R: Runtime> Clone for TrayHandles<R> {
    fn clone(&self) -> Self {
        Self {
            tray: self.tray.clone(),
            menu: self.menu.clone(),
            attention_item: self.attention_item.clone(),
            mic_item: self.mic_item.clone(),
            base_icon: self.base_icon.clone(),
        }
    }
}

enum TrayBackend<R: Runtime> {
    /// `install` has not run yet.
    Pending,
    Installed(TrayHandles<R>),
    /// `install` ran and the platform cannot show a tray; the reason is in the status.
    Unavailable,
}

struct TrayInner<R: Runtime> {
    status: TrayStatus,
    mic_guests: Vec<String>,
    backend: TrayBackend<R>,
}

impl<R: Runtime> TrayInner<R> {
    fn view(&self) -> TrayView {
        TrayView {
            count: self.status.count,
            mic_guests: self.mic_guests.clone(),
        }
    }
}

/// App-managed tray state. `inner` is never held across a call into the OS tray, so a
/// count update from a blocking thread cannot deadlock against `install` on the main thread.
/// `apply_lock` serializes OS tray writes; it is only ever `try_lock`ed, never waited on.
pub struct TrayController<R: Runtime> {
    inner: Mutex<TrayInner<R>>,
    apply_lock: Mutex<()>,
}

impl<R: Runtime> Default for TrayController<R> {
    fn default() -> Self {
        Self {
            inner: Mutex::new(TrayInner {
                status: TrayStatus::unavailable(REASON_NOT_INITIALIZED, 0),
                mic_guests: Vec::new(),
                backend: TrayBackend::Pending,
            }),
            apply_lock: Mutex::new(()),
        }
    }
}

impl<R: Runtime> TrayController<R> {
    pub fn status(&self) -> TrayStatus {
        self.inner.lock().status.clone()
    }

    fn is_pending(&self) -> bool {
        matches!(self.inner.lock().backend, TrayBackend::Pending)
    }

    /// Records that the platform cannot show a tray. The count keeps tracking, so the
    /// in-app header badge and the command result stay truthful.
    pub fn mark_unavailable(&self, reason: &str) -> TrayStatus {
        let mut inner = self.inner.lock();
        inner.backend = TrayBackend::Unavailable;
        inner.status = TrayStatus::unavailable(reason, inner.status.count);
        inner.status.clone()
    }

    fn mark_installed(&self, handles: TrayHandles<R>) {
        let mut inner = self.inner.lock();
        inner.backend = TrayBackend::Installed(handles);
        inner.status = TrayStatus::available(inner.status.count);
    }

    /// Stores `count` and pushes it to the OS tray when one is installed.
    pub fn apply_count(&self, count: u32) -> TrayStatus {
        self.apply(|inner| inner.status.count = count)
    }

    /// Stores the guests talking into the virtual microphone and pushes them to the OS tray.
    pub fn apply_mic_guests(&self, guests: Vec<String>) -> TrayStatus {
        self.apply(|inner| inner.mic_guests = guests)
    }

    /// Applies `update` to the stored view and pushes the view to the OS tray when one is
    /// installed.
    ///
    /// OS writes are serialized by `apply_lock` and always carry the latest stored view, so
    /// concurrent callers cannot leave a stale view on the tray. A caller that finds the lock
    /// held returns at once: waiting could deadlock `install` on the main thread against a
    /// holder whose OS call is marshalled to that thread. The holder re-checks the stored
    /// view after releasing and pushes again when it changed, so no store is lost.
    fn apply(&self, update: impl FnOnce(&mut TrayInner<R>)) -> TrayStatus {
        let handles = {
            let mut inner = self.inner.lock();
            update(&mut inner);
            let installed: Option<TrayHandles<R>> = match &inner.backend {
                TrayBackend::Installed(handles) => Some(handles.clone()),
                TrayBackend::Pending | TrayBackend::Unavailable => None,
            };
            match installed {
                Some(handles) => handles,
                None => return inner.status.clone(),
            }
        };
        loop {
            let Some(apply) = self.apply_lock.try_lock() else {
                return self.status();
            };
            let pushed = self.inner.lock().view();
            let outcome = push_view_to_tray(&handles, &pushed);
            self.record_push_outcome(outcome);
            drop(apply);
            if self.inner.lock().view() == pushed {
                return self.status();
            }
        }
    }

    fn record_push_outcome(&self, outcome: tauri::Result<()>) {
        let mut inner = self.inner.lock();
        match outcome {
            Ok(()) => {
                if inner.status.reason.as_deref() == Some(REASON_UPDATE_FAILED) {
                    inner.status.reason = None;
                }
            }
            Err(error) => {
                tracing::warn!("failed to update the tray: {error}");
                inner.status.reason = Some(REASON_UPDATE_FAILED.to_string());
            }
        }
    }
}

fn push_view_to_tray<R: Runtime>(handles: &TrayHandles<R>, view: &TrayView) -> tauri::Result<()> {
    let count = view.count;
    let label = attention_label(count);
    handles.attention_item.set_text(&label)?;
    let microphone = microphone_label(&view.mic_guests);
    let listed = handles.menu.get(MENU_MIC_ID).is_some();
    match &microphone {
        Some(text) => {
            handles.mic_item.set_text(text)?;
            if !listed {
                handles.menu.insert(&handles.mic_item, 1)?;
            }
        }
        None if listed => handles.menu.remove(&handles.mic_item)?,
        None => {}
    }
    let tooltip = microphone.unwrap_or(label);
    #[cfg(target_os = "macos")]
    {
        macos::apply_count(&handles.tray, count)?;
        handles.tray.set_tooltip(Some(&tooltip))
    }
    #[cfg(target_os = "windows")]
    {
        windows::apply_count(&handles.tray, &handles.base_icon, count, &tooltip)
    }
    #[cfg(target_os = "linux")]
    {
        // AppIndicator has no tooltip; the menu line carries the microphone state.
        let _ = tooltip;
        linux::apply_count(&handles.tray, count)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = (&handles.tray, &handles.base_icon, tooltip);
        Ok(())
    }
}

fn controller<R: Runtime>(app: &AppHandle<R>) -> tauri::State<'_, TrayController<R>> {
    if app.try_state::<TrayController<R>>().is_none() {
        // `manage` keeps the first value if another thread won the race.
        app.manage(TrayController::<R>::default());
    }
    app.state::<TrayController<R>>()
}

/// Current tray status without touching the OS.
pub fn tray_status<R: Runtime>(app: &AppHandle<R>) -> TrayStatus {
    controller(app).status()
}

/// Feeds the attention count to the tray, returning `Err` when an installed tray's OS update
/// failed (for actor retry scheduling) and `Ok(status)` otherwise.
pub fn apply_attention_count<R: Runtime>(
    app: &AppHandle<R>,
    count: u32,
) -> Result<TrayStatus, String> {
    let status = controller(app).apply_count(count);
    if status.reason.as_deref() == Some(REASON_UPDATE_FAILED) {
        return Err("tray update failed".to_string());
    }
    Ok(status)
}

/// Feeds the attention count to the tray. Called by [`apply_attention_count`] and tests.
///
/// Blocking: an installed tray marshals the update to the main thread and waits for it, so
/// async callers run this through `ferryx_foundation::blocking::run_blocking`.
pub fn set_attention_count<R: Runtime>(app: &AppHandle<R>, count: u32) -> TrayStatus {
    controller(app).apply_count(count)
}

/// Shows which remote desktop guests talk into this host's virtual microphone (empty clears it).
///
/// Blocking for the same reason as [`set_attention_count`].
pub fn set_microphone_guests<R: Runtime>(app: &AppHandle<R>, guests: Vec<String>) -> TrayStatus {
    controller(app).apply_mic_guests(guests)
}

/// Builds the tray once and replays the last recorded count into it. Idempotent: later calls
/// return the stored status. Never panics: an unsupported platform yields `supported: false`.
///
/// Blocking (Linux probes the session bus), so it must run on the main thread during setup or
/// on a blocking thread, never on a Tokio worker.
pub fn install<R: Runtime>(app: &AppHandle<R>) -> TrayStatus {
    let state = controller(app);
    if !state.is_pending() {
        return state.status();
    }
    match build_tray(app) {
        Ok(handles) => {
            state.mark_installed(handles);
            state.apply(|_| {})
        }
        Err(reason) => state.mark_unavailable(reason),
    }
}

fn build_tray<R: Runtime>(app: &AppHandle<R>) -> Result<TrayHandles<R>, &'static str> {
    #[cfg(target_os = "linux")]
    linux::probe_indicator_host()?;

    let Some(icon) = app.default_window_icon().cloned() else {
        return Err(REASON_ICON_MISSING);
    };
    let icon = icon.to_owned();
    // libappindicator and the platform tray backends panic on some broken sessions; a panic
    // here must not take the app down.
    match std::panic::catch_unwind(AssertUnwindSafe(|| build_tray_icon(app, icon))) {
        Ok(Ok(handles)) => Ok(handles),
        Ok(Err(error)) => {
            tracing::warn!("tray icon creation failed: {error}");
            Err(init_failure_reason())
        }
        Err(_) => {
            tracing::warn!("tray icon creation panicked");
            Err(init_failure_reason())
        }
    }
}

fn init_failure_reason() -> &'static str {
    if cfg!(target_os = "linux") {
        REASON_LINUX_INDICATOR_UNAVAILABLE
    } else {
        REASON_INIT_FAILED
    }
}

fn build_tray_icon<R: Runtime>(
    app: &AppHandle<R>,
    icon: Image<'static>,
) -> tauri::Result<TrayHandles<R>> {
    let toggle = MenuItem::with_id(app, MENU_TOGGLE_ID, "Show/Hide Ferryx", true, None::<&str>)?;
    let attention_item = MenuItem::with_id(
        app,
        MENU_ATTENTION_ID,
        attention_label(0),
        false,
        None::<&str>,
    )?;
    let mic_item = MenuItem::with_id(app, MENU_MIC_ID, "", false, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, MENU_QUIT_ID, "Quit Ferryx", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&toggle, &attention_item, &separator, &quit])?;

    let builder = TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon.clone())
        .tooltip(attention_label(0))
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(handle_menu_event::<R>);
    #[cfg(target_os = "macos")]
    let builder = macos::configure(builder);
    let tray = builder.build(app)?;
    Ok(TrayHandles {
        tray,
        menu,
        attention_item,
        mic_item,
        base_icon: icon,
    })
}

fn handle_menu_event<R: Runtime>(app: &AppHandle<R>, event: MenuEvent) {
    match event.id().as_ref() {
        MENU_TOGGLE_ID => toggle_main_window(app),
        MENU_QUIT_ID => app.exit(0),
        _ => {}
    }
}

fn toggle_main_window<R: Runtime>(app: &AppHandle<R>) {
    let Some(window) = app.get_window(MAIN_WINDOW_LABEL) else {
        return;
    };
    let shown = window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(false);
    if shown {
        if let Err(error) = window.hide() {
            tracing::warn!("failed to hide main window from tray: {error}");
        }
    } else {
        reveal_main_window(app);
    }
}

/// Set once the main window has been revealed by any path (tray, summon hotkey, startup).
/// The startup reveal (Todo 40) checks it so a window the user already summoned is not
/// revealed a second time.
#[derive(Default)]
pub struct MainWindowRevealLatch(AtomicBool);

fn reveal_latch<R: Runtime>(app: &AppHandle<R>) -> tauri::State<'_, MainWindowRevealLatch> {
    if app.try_state::<MainWindowRevealLatch>().is_none() {
        app.manage(MainWindowRevealLatch::default());
    }
    app.state::<MainWindowRevealLatch>()
}

/// Marks the main window revealed. Returns `true` only for the first caller.
pub fn mark_main_window_revealed<R: Runtime>(app: &AppHandle<R>) -> bool {
    !reveal_latch(app).0.swap(true, Ordering::AcqRel)
}

pub fn main_window_revealed<R: Runtime>(app: &AppHandle<R>) -> bool {
    reveal_latch(app).0.load(Ordering::Acquire)
}

/// Shows, unminimizes and focuses the main window. Idempotent; returns whether the window
/// exists.
pub fn reveal_main_window<R: Runtime>(app: &AppHandle<R>) -> bool {
    let Some(window) = app.get_window(MAIN_WINDOW_LABEL) else {
        return false;
    };
    mark_main_window_revealed(app);
    if window.is_minimized().unwrap_or(false) {
        if let Err(error) = window.unminimize() {
            tracing::warn!("failed to unminimize main window: {error}");
        }
    }
    if let Err(error) = window.show() {
        tracing::warn!("failed to show main window: {error}");
    }
    if let Err(error) = window.set_focus() {
        tracing::warn!("failed to focus main window: {error}");
    }
    true
}

/// Tray status for the Settings status line.
#[tauri::command]
pub async fn cmd_tray_status<R: Runtime>(app: AppHandle<R>) -> Result<TrayStatus, IpcError> {
    Ok(tray_status(&app))
}

/// Applies (or clears, with `None`/empty) the global summon hotkey.
#[tauri::command]
pub async fn cmd_global_hotkey_set<R: Runtime>(
    app: AppHandle<R>,
    accelerator: Option<String>,
) -> Result<hotkey::HotkeyRegistrationStatus, IpcError> {
    ferryx_foundation::blocking::run_blocking(move || {
        Ok(hotkey::apply_summon_hotkey(&app, accelerator.as_deref()))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_app() -> tauri::App<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app")
    }

    #[test]
    fn attention_label_shows_count_only_when_positive() {
        assert_eq!(attention_label(0), "Ferryx");
        assert_eq!(attention_label(1), "Ferryx (1)");
        assert_eq!(attention_label(42), "Ferryx (42)");
        assert_eq!(attention_label(u32::MAX), format!("Ferryx ({})", u32::MAX));
    }

    #[test]
    fn microphone_label_names_every_guest_talking() {
        assert_eq!(microphone_label(&[]), None);
        assert_eq!(
            microphone_label(&["MacBook Air".to_owned()]).as_deref(),
            Some("Microphone in use by MacBook Air")
        );
        assert_eq!(
            microphone_label(&["Air".to_owned(), "Phone".to_owned()]).as_deref(),
            Some("Microphone in use by Air, Phone")
        );
    }

    #[test]
    fn microphone_guests_and_count_are_kept_side_by_side() {
        let controller = TrayController::<tauri::test::MockRuntime>::default();
        controller.apply_count(3);
        controller.apply_mic_guests(vec!["Air".to_owned()]);
        let view = controller.inner.lock().view();
        assert_eq!(
            view,
            TrayView {
                count: 3,
                mic_guests: vec!["Air".to_owned()],
            }
        );
        controller.apply_mic_guests(Vec::new());
        assert_eq!(controller.status().count, 3);
        assert!(controller.inner.lock().view().mic_guests.is_empty());
    }

    #[test]
    fn uninstalled_tray_tracks_count_and_reports_not_initialized() {
        let app = mock_app();
        let status = set_attention_count(app.handle(), 7);
        assert_eq!(status, TrayStatus::unavailable(REASON_NOT_INITIALIZED, 7));
        assert_eq!(tray_status(app.handle()).count, 7);
        assert_eq!(set_attention_count(app.handle(), 0).count, 0);
    }

    #[test]
    fn unavailable_backend_keeps_reason_and_tracks_count_without_panic() {
        let app = mock_app();
        set_attention_count(app.handle(), 3);
        let status = controller(app.handle()).mark_unavailable(REASON_LINUX_INDICATOR_UNAVAILABLE);
        assert_eq!(
            status,
            TrayStatus::unavailable(REASON_LINUX_INDICATOR_UNAVAILABLE, 3)
        );

        let updated = set_attention_count(app.handle(), 9);
        assert!(!updated.supported);
        assert_eq!(
            updated.reason.as_deref(),
            Some(REASON_LINUX_INDICATOR_UNAVAILABLE)
        );
        assert_eq!(updated.count, 9);
    }

    #[test]
    fn install_is_idempotent_once_the_backend_is_decided() {
        let app = mock_app();
        controller(app.handle()).mark_unavailable(REASON_LINUX_INDICATOR_UNAVAILABLE);
        // No OS tray is touched: the decided backend is returned as is.
        let status = install(app.handle());
        assert_eq!(
            status.reason.as_deref(),
            Some(REASON_LINUX_INDICATOR_UNAVAILABLE)
        );
        assert_eq!(install(app.handle()), status);
    }

    #[test]
    fn tray_status_serializes_camel_case_for_settings() {
        let status = TrayStatus::unavailable(REASON_LINUX_INDICATOR_UNAVAILABLE, 2);
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            serde_json::json!({
                "supported": false,
                "reason": "LINUX_INDICATOR_UNAVAILABLE",
                "count": 2
            })
        );
        assert_eq!(
            serde_json::to_value(TrayStatus::available(0)).unwrap(),
            serde_json::json!({ "supported": true, "reason": null, "count": 0 })
        );
    }

    #[test]
    fn reveal_latch_reports_first_reveal_once() {
        let app = mock_app();
        assert!(!main_window_revealed(app.handle()));
        assert!(mark_main_window_revealed(app.handle()));
        assert!(!mark_main_window_revealed(app.handle()));
        assert!(main_window_revealed(app.handle()));
    }

    #[test]
    fn reveal_without_main_window_is_a_noop() {
        let app = mock_app();
        assert!(!reveal_main_window(app.handle()));
        assert!(!main_window_revealed(app.handle()));
    }
}
