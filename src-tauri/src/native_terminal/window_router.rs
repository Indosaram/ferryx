//! `src-tauri` adapter registering [`crate::window_registry::WindowRegistry`] as the
//! [`ferryx_native_terminal_host::TerminalWindowRouter`].

use std::any::Any;
use std::sync::Arc;

use ferryx_native_terminal_host::{register_terminal_window_router, TerminalWindowRouter};
use tauri::{AppHandle, Manager, Runtime};

use crate::window_registry::WindowRegistry;

struct TauriWindowRouter;

impl TauriWindowRouter {
    fn with_registry<T>(app_any: &dyn Any, f: impl FnOnce(&WindowRegistry) -> T) -> Option<T> {
        if let Some(app) = app_any.downcast_ref::<AppHandle<tauri::Wry>>() {
            return app.try_state::<WindowRegistry>().map(|r| f(r.inner()));
        }
        if let Some(app) = app_any.downcast_ref::<AppHandle<tauri::test::MockRuntime>>() {
            return app.try_state::<WindowRegistry>().map(|r| f(r.inner()));
        }
        None
    }
}

impl TerminalWindowRouter for TauriWindowRouter {
    fn owner_label(&self, app_any: &dyn Any, session_id: &str) -> Option<String> {
        Self::with_registry(app_any, |registry| registry.owner(session_id)).flatten()
    }

    fn viewer_labels(&self, app_any: &dyn Any, session_id: &str) -> Vec<String> {
        Self::with_registry(app_any, |registry| registry.viewers_of(session_id)).unwrap_or_default()
    }

    fn record_viewer(&self, app_any: &dyn Any, session_id: &str, window_label: &str) {
        use crate::window_registry::record_viewer;
        if let Some(app) = app_any.downcast_ref::<AppHandle<tauri::Wry>>() {
            record_viewer(app, session_id, window_label);
        } else if let Some(app) = app_any.downcast_ref::<AppHandle<tauri::test::MockRuntime>>() {
            record_viewer(app, session_id, window_label);
        }
    }
}

/// Ensures the desktop `WindowRegistry`-backed router is installed once.
pub(crate) fn ensure_installed() {
    register_terminal_window_router(Arc::new(TauriWindowRouter));
}

#[allow(dead_code)]
pub(crate) fn ensure_installed_for_app<R: Runtime>(_app: &AppHandle<R>) {
    ensure_installed();
}
