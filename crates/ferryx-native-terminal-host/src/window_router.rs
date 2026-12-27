//! Window routing seam connecting the native terminal host to `src-tauri`'s `WindowRegistry`.
//!
//! `src-tauri` registers a [`TerminalWindowRouter`] implementation that reads the per-app
//! `WindowRegistry` managed on `AppHandle<R>`. When no router is registered (standalone unit
//! tests), every helper falls back to single-window primary/broadcast routing.

use std::any::Any;
use std::sync::{Arc, OnceLock};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, Runtime, Window};

pub const PRIMARY_WINDOW_LABEL: &str = "main";
pub const SECONDARY_WINDOW_PREFIX: &str = "ws-";

/// True for windows that host the Ferryx shell: primary or a `ws-` secondary window.
pub fn is_app_window_label(label: &str) -> bool {
    label == PRIMARY_WINDOW_LABEL || label.starts_with(SECONDARY_WINDOW_PREFIX)
}

/// Process-wide hook supplied by `src-tauri` to query and update the per-app `WindowRegistry`.
pub trait TerminalWindowRouter: Send + Sync + 'static {
    /// Owning window label for `session_id`, if any.
    fn owner_label(&self, app_any: &dyn Any, session_id: &str) -> Option<String>;

    /// All viewer window labels (owner included, sorted) for `session_id`.
    fn viewer_labels(&self, app_any: &dyn Any, session_id: &str) -> Vec<String>;

    /// Records `window_label` as a viewer of `session_id` (and owner if it has none).
    fn record_viewer(&self, app_any: &dyn Any, session_id: &str, window_label: &str);
}

static WINDOW_ROUTER: OnceLock<Arc<dyn TerminalWindowRouter>> = OnceLock::new();

/// Registers the desktop `TerminalWindowRouter`. Safe to call multiple times; the first wins.
pub fn register_terminal_window_router(router: Arc<dyn TerminalWindowRouter>) {
    let _ = WINDOW_ROUTER.set(router);
}

fn live_app_window<R: Runtime>(app: &AppHandle<R>, label: &str) -> Option<Window<R>> {
    if !is_app_window_label(label) {
        return None;
    }
    app.get_window(label)
}

/// Primary app window (`PRIMARY_WINDOW_LABEL`), else the first live app window by label.
pub fn primary_window<R: Runtime>(app: &AppHandle<R>) -> Option<Window<R>> {
    if let Some(window) = app.get_window(PRIMARY_WINDOW_LABEL) {
        return Some(window);
    }
    let mut windows: Vec<(String, Window<R>)> = app
        .windows()
        .into_iter()
        .filter(|(label, _)| is_app_window_label(label))
        .collect();
    windows.sort_by(|a, b| a.0.cmp(&b.0));
    windows.into_iter().next().map(|(_, window)| window)
}

/// The window owning `session_id` if it is still alive, else the primary window.
pub fn window_for_session<R: Runtime>(app: &AppHandle<R>, session_id: &str) -> Option<Window<R>> {
    let owner = WINDOW_ROUTER
        .get()
        .and_then(|router| router.owner_label(app, session_id))
        .and_then(|label| live_app_window(app, &label));
    owner.or_else(|| primary_window(app))
}

/// Records `window_label` as a viewer of `session_id` when a router is registered.
pub fn record_viewer<R: Runtime>(app: &AppHandle<R>, session_id: &str, window_label: &str) {
    if let Some(router) = WINDOW_ROUTER.get() {
        router.record_viewer(app, session_id, window_label);
    }
}

/// Emits a session-scoped event to every live window presenting the session (owner and viewers);
/// when none is known and alive, broadcasts via `app.emit`.
pub fn emit_to_session_owner<R: Runtime, S: Serialize + Clone>(
    app: &AppHandle<R>,
    session_id: &str,
    event: &str,
    payload: S,
) -> tauri::Result<()> {
    ferryx_foundation::debug::record_webview_emit(event, &payload);
    let labels: Vec<String> = WINDOW_ROUTER
        .get()
        .map(|router| router.viewer_labels(app, session_id))
        .unwrap_or_default()
        .into_iter()
        .filter(|label| live_app_window(app, label).is_some())
        .collect();
    if labels.is_empty() {
        return app.emit(event, payload);
    }
    for label in labels {
        app.emit_to(label.as_str(), event, payload.clone())?;
    }
    Ok(())
}
