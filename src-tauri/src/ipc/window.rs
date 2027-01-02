//! Secondary desktop windows (`ws-<id>`): Tauri window-builder commands and runtime hooks.
//!
//! Pure bounds sanitization, `windows.json` persistence, pending session adoption queues, and
//! move planning live in [`ferryx_foundation::window_layout`].

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use parking_lot::Mutex;
use tauri::{
    AppHandle, Emitter, Manager, Runtime, State, WebviewUrl, WebviewWindowBuilder, Window,
};

pub use ferryx_foundation::window_layout::{
    is_secondary_window_label, merge_windows, multi_window_enabled, new_window_label,
    parse_windows_file, sanitize_bounds, AdoptionDelivery, MovePlan, PendingWindowAdoptions,
    PersistedWindow, WindowBounds, WindowMoveOutcome, WindowSessionsAdoptPayload, MULTI_WINDOW_ENV,
    WINDOWS_FILE_NAME, WINDOW_SESSIONS_ADOPT_EVENT,
};
use ferryx_foundation::window_layout::{
    minimized_visibility_change, plan_move_with, read_windows_file, windows_file_beside,
    write_windows_file, DEFAULT_HEIGHT, DEFAULT_WIDTH, MIN_HEIGHT, MIN_WIDTH, SAVE_DEBOUNCE,
    WEBVIEW_REPORTS_MINIMIZE, WINDOW_TITLE,
};

use crate::ipc::{run_blocking, IpcError, IpcErrorCode};
use crate::window_registry::{is_app_window_label, WindowRegistry, PRIMARY_WINDOW_LABEL};

fn windows_file_path<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf, IpcError> {
    let session_path = crate::ipc::session::get_session_file_path(app)?;
    Ok(windows_file_beside(&session_path))
}

/// Labels the user closed since the last save pass.
fn closed_labels() -> &'static Mutex<HashSet<String>> {
    static CLOSED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    CLOSED.get_or_init(|| Mutex::new(HashSet::new()))
}

static SAVE_DIRTY: AtomicBool = AtomicBool::new(false);
static SAVE_RUNNING: AtomicBool = AtomicBool::new(false);

/// Current logical placement of a live window.
fn window_placement<R: Runtime>(window: &Window<R>) -> Option<PersistedWindow> {
    let scale = window.scale_factor().ok().filter(|scale| *scale > 0.0)?;
    let position = window.outer_position().ok()?.to_logical::<f64>(scale);
    let size = window.inner_size().ok()?.to_logical::<f64>(scale);
    Some(PersistedWindow {
        label: window.label().to_string(),
        x: position.x,
        y: position.y,
        width: size.width,
        height: size.height,
    })
}

fn live_secondary_placements<R: Runtime>(app: &AppHandle<R>) -> Vec<PersistedWindow> {
    let closed = closed_labels().lock().clone();
    let mut placements: Vec<PersistedWindow> = app
        .windows()
        .into_iter()
        .filter(|(label, _)| is_secondary_window_label(label) && !closed.contains(label))
        // A minimized window reports a meaningless position; keep its last saved placement.
        .filter(|(_, window)| !matches!(window.is_minimized(), Ok(true)))
        .filter_map(|(_, window)| window_placement(&window))
        .collect();
    placements.sort_by(|a, b| a.label.cmp(&b.label));
    placements
}

/// Writes one merged snapshot of the secondary window list.
async fn save_windows<R: Runtime>(app: &AppHandle<R>) -> Result<(), IpcError> {
    let path = windows_file_path(app)?;
    let live = live_secondary_placements(app);
    let closed = std::mem::take(&mut *closed_labels().lock());
    run_blocking(move || write_windows_file(&path, &live, &closed)).await
}

/// Schedules a debounced save; calls within the debounce window collapse into one write.
pub fn schedule_windows_save<R: Runtime>(app: &AppHandle<R>) {
    // A single total order across both flags closes the worker-exit handoff race.
    SAVE_DIRTY.store(true, Ordering::SeqCst);
    if SAVE_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
        loop {
            tokio::time::sleep(SAVE_DEBOUNCE).await;
            SAVE_DIRTY.store(false, Ordering::SeqCst);
            if let Err(error) = save_windows(&app).await {
                tracing::warn!(?error, "Could not save the window list");
            }
            if SAVE_DIRTY.load(Ordering::SeqCst) {
                continue;
            }
            SAVE_RUNNING.store(false, Ordering::SeqCst);
            // A caller either started a successor or left dirty work for us to reclaim.
            if !SAVE_DIRTY.load(Ordering::SeqCst) || SAVE_RUNNING.swap(true, Ordering::SeqCst) {
                break;
            }
        }
    }));
}

/// Window event hook: placement changes of a secondary window are persisted.
pub fn note_window_geometry_changed<R: Runtime>(window: &Window<R>) {
    if is_secondary_window_label(window.label()) {
        schedule_windows_save(window.app_handle());
    }
    sync_minimized_webview_visibility(window);
}

fn minimized_webviews() -> &'static Mutex<HashSet<String>> {
    static HIDDEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    HIDDEN.get_or_init(|| Mutex::new(HashSet::new()))
}

fn sync_minimized_webview_visibility<R: Runtime>(window: &Window<R>) {
    if WEBVIEW_REPORTS_MINIMIZE || !is_app_window_label(window.label()) {
        return;
    }
    let Ok(minimized) = window.is_minimized() else {
        return;
    };
    let Some(visible) =
        minimized_visibility_change(&mut minimized_webviews().lock(), window.label(), minimized)
    else {
        return;
    };
    let Some(webview) = window.app_handle().get_webview(window.label()) else {
        return;
    };
    let outcome = if visible {
        webview.show().and_then(|()| webview.set_focus())
    } else {
        webview.hide()
    };
    if let Err(error) = outcome {
        tracing::debug!(
            ?error,
            label = window.label(),
            visible,
            "Could not sync webview visibility with the minimized window"
        );
    }
}

/// Whether another app window stays open to take over the panes of `label`.
fn has_other_app_window<R: Runtime>(app: &AppHandle<R>, label: &str) -> bool {
    app_window_labels(app).iter().any(|open| open != label)
}

/// Window event hook: a user-closed secondary window is dropped from the saved list. App quit
/// does not request a close per window, so windows open at quit stay listed and come back. Closing
/// the last window quits the app with nobody to take its panes over, so that window stays listed.
pub fn note_window_close_requested<R: Runtime>(window: &Window<R>) {
    if is_secondary_window_label(window.label())
        && has_other_app_window(window.app_handle(), window.label())
    {
        closed_labels().lock().insert(window.label().to_string());
        crate::ipc::session::note_window_closed_by_user(window.label());
        schedule_windows_save(window.app_handle());
    }
}

#[cfg(all(target_os = "windows", feature = "native-terminal"))]
fn windows_focus_registrations() -> &'static Mutex<std::collections::HashMap<String, isize>> {
    static REGISTRATIONS: OnceLock<Mutex<std::collections::HashMap<String, isize>>> =
        OnceLock::new();
    REGISTRATIONS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Window event hook: releases per-window native state of a destroyed secondary window.
pub fn note_window_destroyed<R: Runtime>(window: &Window<R>) {
    minimized_webviews().lock().remove(window.label());
    // Adoptions queued for a window that never booted must not outlive it; the sessions they
    // named were re-owned to this window and are handed on as orphans by the destroy hook.
    if let Some(pending) = window.app_handle().try_state::<PendingWindowAdoptions>() {
        pending.forget(window.label());
    }
    #[cfg(all(target_os = "windows", feature = "native-terminal"))]
    if let Some(root_hwnd) = windows_focus_registrations().lock().remove(window.label()) {
        crate::native_terminal::platform::windows_focus::unregister_windows_terminal_focus_window(
            root_hwnd,
        );
    }
}

/// Builds a secondary app window with the `main` window's attributes and runs the per-window
/// setup. `bounds` places it; without them it opens centered at the default size.
async fn build_app_window<R: Runtime>(
    app: &AppHandle<R>,
    label: &str,
    bounds: Option<WindowBounds>,
) -> Result<String, IpcError> {
    if !is_secondary_window_label(label) {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!("{label} is not a secondary window label"),
        ));
    }
    if app.get_window(label).is_some() {
        return Ok(label.to_string());
    }
    let url = WebviewUrl::App(PathBuf::from(format!("index.html?window={label}")));
    let builder = WebviewWindowBuilder::new(app, label, url)
        .title(WINDOW_TITLE)
        .min_inner_size(MIN_WIDTH, MIN_HEIGHT)
        .resizable(true)
        .fullscreen(false);
    #[cfg(target_os = "macos")]
    let builder = builder
        .transparent(true)
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.transparent(false);
    let builder = match bounds.and_then(sanitize_bounds) {
        Some(bounds) => builder
            .inner_size(bounds.width, bounds.height)
            .position(bounds.x, bounds.y),
        None => builder.inner_size(DEFAULT_WIDTH, DEFAULT_HEIGHT).center(),
    };
    let window = builder
        .build()
        .map_err(|error| IpcError::internal(format!("Could not create window {label}: {error}")))?;

    // AppKit setup (file drop view, first responder) must run on the main thread.
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let target = window.clone();
    window
        .run_on_main_thread(move || {
            let result = crate::configure_app_window(&target).map_err(|error| error.to_string());
            let _ = sender.send(result);
        })
        .map_err(|error| IpcError::internal(format!("Could not schedule window setup: {error}")))?;
    match receiver.await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(label, %error, "Window setup failed"),
        Err(_) => tracing::warn!(label, "Main thread stopped before window setup completed"),
    }

    #[cfg(all(target_os = "windows", feature = "native-terminal"))]
    {
        let surface_host = app
            .state::<crate::native_terminal::surface_host::NativeTerminalSurfaceHostState>()
            .inner()
            .clone();
        if let Some(root_hwnd) =
            crate::native_terminal::platform::windows_focus::register_windows_terminal_focus_window(
                &window.as_ref().window(),
                surface_host,
            )
        {
            windows_focus_registrations()
                .lock()
                .insert(label.to_string(), root_hwnd);
        }
    }

    schedule_windows_save(app);
    Ok(label.to_string())
}

/// Opens a new secondary window and returns its label.
pub async fn create_app_window<R: Runtime>(
    app: &AppHandle<R>,
    bounds: Option<WindowBounds>,
) -> Result<String, IpcError> {
    build_app_window(app, &new_window_label(), bounds).await
}

/// Recreates the saved secondary windows. Called once after `main` is set up, and only when
/// [`multi_window_enabled`].
pub async fn restore_saved_windows<R: Runtime>(
    app: &AppHandle<R>,
) -> Result<Vec<String>, IpcError> {
    let path = windows_file_path(app)?;
    let saved = run_blocking(move || Ok(read_windows_file(&path))).await?;
    let mut restored = Vec::with_capacity(saved.len());
    for entry in saved {
        match build_app_window(app, &entry.label, Some(entry.bounds())).await {
            Ok(label) => restored.push(label),
            Err(error) => tracing::warn!(label = %entry.label, ?error, "Could not restore window"),
        }
    }
    Ok(restored)
}

/// Open app window labels, `main` first and the rest sorted.
pub fn app_window_labels<R: Runtime>(app: &AppHandle<R>) -> Vec<String> {
    let mut labels: Vec<String> = app
        .windows()
        .into_keys()
        .filter(|label| is_app_window_label(label))
        .collect();
    labels.sort_by(|a, b| {
        (a != PRIMARY_WINDOW_LABEL)
            .cmp(&(b != PRIMARY_WINDOW_LABEL))
            .then_with(|| a.cmp(b))
    });
    labels
}

/// Opens a new desktop window and returns its label (`ws-<id>`).
#[tauri::command]
pub async fn cmd_window_new<R: Runtime>(
    app: AppHandle<R>,
    bounds: Option<WindowBounds>,
    clone_from: Option<String>,
) -> Result<String, IpcError> {
    if let Some(source) = clone_from.as_deref() {
        if !is_app_window_label(source) || app.get_window(source).is_none() {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                format!("Window {source} is not open"),
            ));
        }
    }
    let label = new_window_label();
    let Some(source) = clone_from else {
        return build_app_window(&app, &label, bounds).await;
    };
    // Until the window is open its copied file looks like a closed window's.
    crate::ipc::session::assign_window_session(&label, &source);
    let built = match crate::ipc::session::clone_window_session(&app, &source, &label).await {
        Ok(()) => build_app_window(&app, &label, bounds).await,
        Err(error) => Err(error),
    };
    crate::ipc::session::release_window_session(&label);
    built
}

/// Labels of the open app windows (`main` and `ws-*`).
#[tauri::command]
pub fn cmd_window_list<R: Runtime>(app: AppHandle<R>) -> Vec<String> {
    app_window_labels(&app)
}

/// Validates a move request without touching any window or session. A session may leave the
/// calling window only when that window owns it or nobody has recorded an owner yet.
pub fn plan_move(
    registry: &WindowRegistry,
    source_label: &str,
    target_label: Option<&str>,
    backend_session_ids: &[String],
) -> Result<MovePlan, IpcError> {
    plan_move_with(
        |id| registry.owner(id),
        source_label,
        target_label,
        backend_session_ids,
    )
}

/// Flips ownership of the planned sessions to `target_label` and tells only that window to adopt
/// them. Nothing here closes, kills or re-spawns a session: the daemon PTY keeps running and the
/// target attaches a new surface to it, replaying from the ring buffer.
pub fn apply_move<R: Runtime>(
    app: &AppHandle<R>,
    registry: &WindowRegistry,
    pending: &PendingWindowAdoptions,
    target_label: &str,
    plan: MovePlan,
    workspace_id: Option<String>,
    attempt_generations: BTreeMap<String, u64>,
) -> Result<WindowMoveOutcome, IpcError> {
    if !is_app_window_label(target_label) || app.get_window(target_label).is_none() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!("Window {target_label} is not open"),
        ));
    }
    for session_id in &plan.movable {
        registry.set_owner(session_id, target_label);
        crate::window_registry::note_pane_shown(app, session_id);
    }
    let payload = WindowSessionsAdoptPayload {
        backend_session_ids: plan.movable.clone(),
        activate: true,
        workspace_id,
        attempt_generations,
    };
    let queued = match pending.deliver(target_label, payload) {
        AdoptionDelivery::Queued => true,
        AdoptionDelivery::Emit(payload) => {
            match app.emit_to(target_label, WINDOW_SESSIONS_ADOPT_EVENT, payload.clone()) {
                Ok(()) => false,
                Err(error) => {
                    tracing::warn!(%error, target = target_label, "Could not deliver an adoption request; queued it");
                    pending.requeue(target_label, payload);
                    true
                }
            }
        }
    };
    Ok(WindowMoveOutcome {
        target_label: target_label.to_string(),
        moved: plan.movable,
        skipped: plan.skipped,
        queued,
    })
}

/// Moves live terminal sessions to another window (`None` opens a new one).
#[tauri::command]
pub async fn cmd_window_move_sessions<R: Runtime>(
    app: AppHandle<R>,
    window: Window<R>,
    registry: State<'_, WindowRegistry>,
    pending: State<'_, PendingWindowAdoptions>,
    target_label: Option<String>,
    backend_session_ids: Vec<String>,
    workspace_id: Option<String>,
) -> Result<WindowMoveOutcome, IpcError> {
    let plan = plan_move(
        &registry,
        window.label(),
        target_label.as_deref(),
        &backend_session_ids,
    )?;
    let target = match target_label {
        Some(label) => label,
        None => create_app_window(&app, None).await?,
    };
    let attempt_generations: BTreeMap<String, u64> = app
        .try_state::<crate::native_terminal::surface_host::NativeTerminalSurfaceHostState>()
        .map(|host| {
            plan.movable
                .iter()
                .filter_map(|id| {
                    host.session_attempt_generation(id)
                        .map(|generation| (id.clone(), generation))
                })
                .collect()
        })
        .unwrap_or_default();
    apply_move(
        &app,
        &registry,
        &pending,
        &target,
        plan,
        workspace_id,
        attempt_generations,
    )
}

/// Adoption requests queued for the calling window while it booted. A window calls this once its
/// `window_sessions_adopt` listener is registered; later requests arrive as events.
#[tauri::command]
pub fn cmd_window_take_pending_adoptions<R: Runtime>(
    window: Window<R>,
    pending: State<'_, PendingWindowAdoptions>,
) -> Vec<WindowSessionsAdoptPayload> {
    pending.take(window.label())
}

#[cfg(test)]
mod tests {
    use super::*;

    type MockWindow = tauri::WebviewWindow<tauri::test::MockRuntime>;

    fn adopt(ids: &[&str]) -> WindowSessionsAdoptPayload {
        WindowSessionsAdoptPayload {
            backend_session_ids: ids.iter().map(|id| id.to_string()).collect(),
            activate: true,
            workspace_id: None,
            attempt_generations: BTreeMap::new(),
        }
    }

    fn two_window_app() -> (tauri::App<tauri::test::MockRuntime>, MockWindow, MockWindow) {
        let app = tauri::test::mock_app();
        let main = tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
            .build()
            .expect("main window");
        let secondary =
            tauri::WebviewWindowBuilder::new(&app, "ws-test", tauri::WebviewUrl::default())
                .build()
                .expect("secondary window");
        (app, main, secondary)
    }

    fn record_adoptions(window: &MockWindow) -> std::sync::mpsc::Receiver<String> {
        use tauri::Listener;
        let (sender, receiver) = std::sync::mpsc::channel();
        window.listen(WINDOW_SESSIONS_ADOPT_EVENT, move |event| {
            let _ = sender.send(event.payload().to_owned());
        });
        receiver
    }

    #[test]
    fn move_to_a_booted_window_flips_ownership_and_emits_only_to_it() {
        let (app, main, secondary) = two_window_app();
        let registry = WindowRegistry::default();
        registry.set_owner("s1", "main");
        let pending = PendingWindowAdoptions::default();
        assert!(pending.take("ws-test").is_empty());
        let main_events = record_adoptions(&main);
        let ws_events = record_adoptions(&secondary);

        let plan = plan_move(&registry, "main", Some("ws-test"), &["s1".to_string()]).unwrap();
        let outcome = apply_move(
            app.handle(),
            &registry,
            &pending,
            "ws-test",
            plan,
            Some("w1".into()),
            BTreeMap::from([("s1".to_string(), 4)]),
        )
        .unwrap();

        assert_eq!(
            outcome,
            WindowMoveOutcome {
                target_label: "ws-test".into(),
                moved: vec!["s1".into()],
                skipped: vec![],
                queued: false,
            }
        );
        assert_eq!(registry.owner("s1").as_deref(), Some("ws-test"));
        let payload: serde_json::Value =
            serde_json::from_str(&ws_events.try_recv().expect("target is told to adopt")).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({
                "backendSessionIds": ["s1"],
                "activate": true,
                "workspaceId": "w1",
                "attemptGenerations": { "s1": 4 },
            })
        );
        assert!(
            main_events.try_recv().is_err(),
            "the source window is not a target"
        );
    }

    #[test]
    fn move_to_a_window_that_has_not_booted_queues_for_its_first_pull() {
        let (app, main, secondary) = two_window_app();
        let registry = WindowRegistry::default();
        let pending = PendingWindowAdoptions::default();
        let main_events = record_adoptions(&main);
        let ws_events = record_adoptions(&secondary);

        let plan = plan_move(&registry, "main", Some("ws-test"), &["s1".to_string()]).unwrap();
        let outcome = apply_move(
            app.handle(),
            &registry,
            &pending,
            "ws-test",
            plan,
            None,
            BTreeMap::new(),
        )
        .unwrap();

        assert!(outcome.queued);
        assert_eq!(registry.owner("s1").as_deref(), Some("ws-test"));
        assert!(
            ws_events.try_recv().is_err(),
            "nothing is emitted to a window that cannot listen yet"
        );
        assert!(main_events.try_recv().is_err());
        assert_eq!(pending.take("ws-test"), vec![adopt(&["s1"])]);
    }

    #[test]
    fn move_to_a_closed_window_is_refused_without_changing_ownership() {
        let (app, _main, _secondary) = two_window_app();
        let registry = WindowRegistry::default();
        registry.set_owner("s1", "main");
        let pending = PendingWindowAdoptions::default();
        let plan = MovePlan {
            movable: vec!["s1".into()],
            skipped: vec![],
        };
        assert!(apply_move(
            app.handle(),
            &registry,
            &pending,
            "ws-gone",
            plan,
            None,
            BTreeMap::new()
        )
        .is_err());
        assert_eq!(registry.owner("s1").as_deref(), Some("main"));
        assert!(pending.take("ws-gone").is_empty());
    }

    #[test]
    fn window_list_puts_main_first_and_skips_non_app_windows() {
        let app = tauri::test::mock_app();
        for label in ["ws-b", "main", "ws-a", "preview-child"] {
            tauri::WebviewWindowBuilder::new(&app, label, tauri::WebviewUrl::default())
                .build()
                .expect("mock window");
        }
        assert_eq!(
            app_window_labels(app.handle()),
            vec!["main", "ws-a", "ws-b"]
        );
    }

    #[test]
    fn only_another_app_window_can_take_over_a_closed_ones_panes() {
        let app = tauri::test::mock_app();
        let build = |label: &str| {
            tauri::WebviewWindowBuilder::new(&app, label, tauri::WebviewUrl::default())
                .build()
                .expect("mock window")
        };
        build("ws-last");
        build("preview-child");
        assert!(!has_other_app_window(app.handle(), "ws-last"));
        build("main");
        assert!(has_other_app_window(app.handle(), "ws-last"));
    }
}
