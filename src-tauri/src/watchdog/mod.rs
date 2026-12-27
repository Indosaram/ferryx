pub mod collector;
#[cfg(test)]
mod tests;

pub use ferryx_foundation::watchdog_collector::{
    heartbeat_cadence, next_heartbeat_wait, run_heartbeat_loop, EvidenceSink, HeartbeatWait,
    MainThreadDispatcher, PendingHeartbeat, ProductionClock, ProductionEvidenceSink, WatchdogClock,
    WatchdogConfig, WatchdogEngine, WatchdogShutdown, WatchdogState, WindowPresence,
};
use std::sync::Arc;
use std::time::Instant;

pub struct TauriMainDispatcher<R: tauri::Runtime> {
    app_handle: tauri::AppHandle<R>,
    /// When set, every heartbeat also refreshes the window presence the loop paces itself by.
    presence: Option<Arc<WatchdogShutdown>>,
}

impl<R: tauri::Runtime> TauriMainDispatcher<R> {
    pub fn new(app_handle: tauri::AppHandle<R>) -> Self {
        Self {
            app_handle,
            presence: None,
        }
    }
}

impl<R: tauri::Runtime> MainThreadDispatcher for TauriMainDispatcher<R> {
    fn dispatch(&self, task: Box<dyn FnOnce() + Send>) -> Result<(), String> {
        let refresh = self
            .presence
            .clone()
            .map(|shared| (shared, self.app_handle.clone()));
        self.app_handle
            .run_on_main_thread(move || {
                task();
                // Already on the main thread, so the window queries are direct calls. This
                // catches what no window event reports (a programmatic hide, a minimize).
                if let Some((shared, app)) = refresh {
                    observe_windows(&shared, &app);
                }
            })
            .map_err(|e| e.to_string())
    }
}

/// Reads the app windows' visibility and focus. Main thread only: there the window
/// queries are direct calls rather than round trips through the event loop.
fn observe_windows<R: tauri::Runtime>(shared: &WatchdogShutdown, app: &tauri::AppHandle<R>) {
    use tauri::Manager;
    let mut visible = false;
    let mut focused = false;
    for window in app.webview_windows().values() {
        if !crate::window_registry::is_app_window_label(window.label()) {
            continue;
        }
        // A window that cannot answer (it is being destroyed) counts as gone.
        let shown = window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(true);
        visible |= shown;
        focused |= shown && window.is_focused().unwrap_or(false);
    }
    shared.update_presence(visible, focused, Instant::now());
}

pub struct WatchdogHandle {
    shutdown: Arc<WatchdogShutdown>,
}

impl WatchdogHandle {
    pub fn stop(&self) {
        self.shutdown.stop();
    }

    pub fn is_stopped(&self) -> bool {
        self.shutdown.is_stopped()
    }

    /// Re-reads window visibility and focus after a window event. Main thread only.
    pub fn observe_windows<R: tauri::Runtime>(&self, app: &tauri::AppHandle<R>) {
        observe_windows(&self.shutdown, app);
    }
}

impl Drop for WatchdogHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn start_watchdog<R: tauri::Runtime>(
    app_handle: tauri::AppHandle<R>,
    config: WatchdogConfig,
) -> WatchdogHandle {
    let shutdown = Arc::new(WatchdogShutdown::new(Instant::now()));
    let handle = WatchdogHandle {
        shutdown: Arc::clone(&shutdown),
    };

    let pid = std::process::id();
    let version = env!("CARGO_PKG_VERSION").to_string();
    let snapshot_tag =
        if config.snapshot_tag == ferryx_foundation::watchdog_collector::DEFAULT_SNAPSHOT_TAG {
            version.clone()
        } else {
            config.snapshot_tag.clone()
        };

    let dispatcher = TauriMainDispatcher {
        app_handle,
        presence: Some(Arc::clone(&shutdown)),
    };
    let clock = ProductionClock;
    let sink = ProductionEvidenceSink::new(pid, version, snapshot_tag);
    let mut engine = WatchdogEngine::new(config);

    let thread_shutdown = Arc::clone(&shutdown);
    let spawn_res = std::thread::Builder::new()
        .name("ferryx-watchdog".to_string())
        .spawn(move || {
            run_heartbeat_loop(&thread_shutdown, &mut engine, &clock, &dispatcher, &sink);
        });

    if let Err(err) = spawn_res {
        tracing::warn!(?err, "Failed to spawn dedicated watchdog thread");
    }

    handle
}
