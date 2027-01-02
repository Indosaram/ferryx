//! Recovery from a macOS WebKit content-process termination.
//!
//! WKWebView runs page content in a separate process. When that process is killed (jetsam under
//! memory pressure, a WebKit crash) the window keeps its frame but paints nothing until someone
//! reloads the webview. `tauri-runtime-wry` reloads on its own, but installing a
//! `Builder::on_web_content_process_terminate` hook replaces that fallback for EVERY webview, so
//! the hook itself must reload: app windows and `browser-*` guest webviews alike.
//!
//! Reloading blindly turns one crash into a reload storm: a page that kills its content process on
//! load would loop forever. [`WebviewCrashLoopGuard`] caps reloads per window label inside a
//! rolling window and suppresses the rest.
//!
//! Reloading an app window also invalidates its native terminal viewers: the GPU surfaces belonged
//! to the destroyed webview, and a fresh page would present stale frames for sessions it no longer
//! shows. Those viewers are dropped per window label. The sessions, their pumps and the daemon are
//! never touched, and session ownership in [`crate::window_registry`] is deliberately left alone:
//! that is the window-close path, which hands sessions to another window.
//!
//! Its remote desktop sessions end too, also when the reload is suppressed: they live in the page,
//! so after a crash nothing in the app shows them or can turn their microphone off. So do its
//! streams of paired hosts' browser tabs, which would otherwise keep their viewer slots.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

#[cfg(all(target_os = "linux", feature = "desktop"))]
#[path = "webview_recovery/linux.rs"]
mod page_crash;
#[cfg(all(windows, feature = "desktop"))]
#[path = "webview_recovery/windows.rs"]
mod page_crash;

/// How far back a label's reloads are counted.
const DEFAULT_RELOAD_WINDOW: Duration = Duration::from_secs(60);
/// Reloads allowed per label inside [`DEFAULT_RELOAD_WINDOW`] before suppression.
const DEFAULT_MAX_RELOADS: usize = 2;

/// What the crash hook did for one termination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadDecision {
    /// The webview was reloaded.
    Reload,
    /// The label already reloaded too often inside the window; left alone.
    Suppress,
}

/// Per-label rate limit for content-process recovery reloads.
///
/// A reload is recorded only when it is granted, so a suppressed label never extends its own ban.
/// Timestamps at least one full window old are pruned before the decision, which makes the window
/// a sliding one rather than a fixed bucket.
#[derive(Debug)]
pub struct WebviewCrashLoopGuard {
    window: Duration,
    max_reloads: usize,
    reloads: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl Default for WebviewCrashLoopGuard {
    fn default() -> Self {
        Self {
            window: DEFAULT_RELOAD_WINDOW,
            max_reloads: DEFAULT_MAX_RELOADS,
            reloads: Mutex::new(HashMap::new()),
        }
    }
}

impl WebviewCrashLoopGuard {
    /// Decides whether `label` may be reloaded at `now`, recording the reload when granted.
    pub fn decide(&self, label: &str, now: Instant) -> ReloadDecision {
        let window = self.window;
        let mut reloads = self.reloads.lock();
        reloads.retain(|_, granted| {
            while granted
                .front()
                .is_some_and(|timestamp| now.saturating_duration_since(*timestamp) >= window)
            {
                granted.pop_front();
            }
            !granted.is_empty()
        });
        if let Some(granted) = reloads.get_mut(label) {
            if granted.len() >= self.max_reloads {
                return ReloadDecision::Suppress;
            }
            granted.push_back(now);
            return ReloadDecision::Reload;
        }
        if self.max_reloads == 0 {
            return ReloadDecision::Suppress;
        }
        let mut granted = VecDeque::with_capacity(self.max_reloads);
        granted.push_back(now);
        reloads.insert(label.to_string(), granted);
        ReloadDecision::Reload
    }
}

/// Shared crash-loop rate limiter for platforms that attach recovery hooks per webview
/// (Windows WebView2 `ProcessFailed`, Linux WebKitGTK `web-process-terminated`).
#[cfg(all(any(windows, target_os = "linux"), feature = "desktop"))]
pub(super) fn shared_crash_guard() -> &'static WebviewCrashLoopGuard {
    static GUARD: std::sync::OnceLock<WebviewCrashLoopGuard> = std::sync::OnceLock::new();
    GUARD.get_or_init(WebviewCrashLoopGuard::default)
}

/// Handles one web content-process termination: rate-limit, drop the window's stale native
/// viewers, then reload.
#[cfg(feature = "desktop")]
pub fn handle_web_content_process_terminated<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    guard: &WebviewCrashLoopGuard,
    now: Instant,
) -> ReloadDecision {
    recover_webview(&LiveWebview(webview), guard, now)
}

/// The two platform calls recovery makes on a live webview, behind a seam so a test can observe
/// the label they receive and whether they ran at all.
#[cfg(feature = "desktop")]
trait WebviewRecoveryTarget {
    /// The webview's window label (`main`, `ws-*`, `browser-*`).
    fn label(&self) -> &str;
    /// Drops the native terminal viewers this label held; returns the affected session ids.
    fn detach_viewers(&self, label: &str) -> Vec<String>;
    /// Ends what only the page that died could show or stop.
    fn end_page(&self);
    /// Reloads the webview.
    fn reload(&self) -> Result<(), String>;
}

#[cfg(feature = "desktop")]
struct LiveWebview<'a, R: tauri::Runtime>(&'a tauri::Webview<R>);

#[cfg(feature = "desktop")]
impl<R: tauri::Runtime> WebviewRecoveryTarget for LiveWebview<'_, R> {
    fn label(&self) -> &str {
        self.0.label()
    }

    fn detach_viewers(&self, label: &str) -> Vec<String> {
        detach_window_viewers(self.0, label)
    }

    fn end_page(&self) {
        end_page(self.0, self.0.label());
    }

    fn reload(&self) -> Result<(), String> {
        self.0.reload().map_err(|error| error.to_string())
    }
}

/// Drops the native terminal viewers held by app window `label`; a guest `browser-*` webview holds
/// none, and a reload must never take a session away from another window.
#[cfg(feature = "desktop")]
fn detach_window_viewers<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    label: &str,
) -> Vec<String> {
    use tauri::Manager;

    if !crate::window_registry::is_app_window_label(label) {
        return Vec::new();
    }
    match webview
        .try_state::<crate::native_terminal::surface_host::NativeTerminalSurfaceHostState>()
    {
        Some(surfaces) => surfaces.forget_window_viewers(label),
        None => Vec::new(),
    }
}

/// Ends the paired browser streams and remote desktop sessions of an app window whose page is gone,
/// microphones first. A guest `browser-*` webview shows none, and its page loads leave its window's
/// alone.
#[cfg(feature = "desktop")]
fn end_page<R: tauri::Runtime>(manager: &impl tauri::Manager<R>, label: &str) {
    if !crate::window_registry::is_app_window_label(label) {
        return;
    }
    end_paired_browser_page(manager, label);
    #[cfg(feature = "remote-desktop")]
    if let Some(state) = manager.try_state::<crate::ipc::remote_desktop::RemoteDesktopState>() {
        state.end_page(label);
    }
}

#[cfg(feature = "desktop")]
fn end_paired_browser_page<R: tauri::Runtime>(manager: &impl tauri::Manager<R>, label: &str) {
    use crate::ipc::paired_browser::PairedBrowserStreams;

    if let Some(streams) = manager.try_state::<PairedBrowserStreams>() {
        streams.end_page(label);
    }
}

/// The start of a page load means the window's previous page is gone, whatever the reason: a
/// reload key, crash recovery or a dev server.
#[cfg(feature = "desktop")]
fn page_load_changed<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    event: tauri::webview::PageLoadEvent,
) {
    if matches!(event, tauri::webview::PageLoadEvent::Started) {
        end_page(webview, webview.label());
    }
}

/// Ends a page's remote desktop sessions and paired browser streams when the page is replaced or
/// its process dies, and the streams when its window closes. It also owns the state every remote
/// desktop command needs, so without these hooks no session can start that would outlive its page.
#[cfg(feature = "desktop")]
pub fn remote_desktop_pages<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    let plugin = tauri::plugin::Builder::<R>::new("ferryx-rd-pages")
        .on_page_load(|webview, payload| page_load_changed(webview, payload.event()))
        .on_event(|app, event| {
            if let tauri::RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::Destroyed,
                ..
            } = event
            {
                end_paired_browser_page(app, label);
            }
        });
    #[cfg(feature = "remote-desktop")]
    let plugin = plugin.setup(|app, _| {
        use tauri::Manager;

        app.manage(crate::ipc::remote_desktop::RemoteDesktopState::default());
        Ok(())
    });
    // macOS reports a dead page through [`handle_web_content_process_terminated`].
    #[cfg(any(windows, target_os = "linux"))]
    let plugin = plugin.on_webview_ready(|webview| {
        if crate::window_registry::is_app_window_label(webview.label()) {
            page_crash::watch(&webview);
        }
    });
    plugin.build()
}

/// The recovery decision plus its side effects for one termination.
#[cfg(feature = "desktop")]
fn recover_webview(
    target: &impl WebviewRecoveryTarget,
    guard: &WebviewCrashLoopGuard,
    now: Instant,
) -> ReloadDecision {
    target.end_page();
    let label = target.label();
    if guard.decide(label, now) == ReloadDecision::Suppress {
        tracing::error!(
            label = %label,
            "webview content process crashed repeatedly within 60s; suppressing reload"
        );
        return ReloadDecision::Suppress;
    }
    let detached = target.detach_viewers(label);
    if !detached.is_empty() {
        tracing::info!(
            label = %label,
            detached_count = detached.len(),
            "detached stale native terminal viewers before webview reload"
        );
    }
    match target.reload() {
        Ok(()) => {
            tracing::warn!(label = %label, "reloaded webview after content process termination")
        }
        Err(error) => tracing::error!(
            label = %label,
            %error,
            "failed to reload webview after content process termination"
        ),
    }
    ReloadDecision::Reload
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, seconds: u64) -> Instant {
        base + Duration::from_secs(seconds)
    }

    #[test]
    fn reloads_are_granted_twice_then_suppressed_until_the_window_slides() {
        let guard = WebviewCrashLoopGuard::default();
        let base = Instant::now();

        assert_eq!(guard.decide("main", at(base, 0)), ReloadDecision::Reload);
        assert_eq!(guard.decide("main", at(base, 10)), ReloadDecision::Reload);
        assert_eq!(guard.decide("main", at(base, 59)), ReloadDecision::Suppress);
        // Both earlier reloads are at least 60s old now, so the label is eligible again.
        assert_eq!(guard.decide("main", at(base, 75)), ReloadDecision::Reload);
    }

    #[test]
    fn a_suppressed_label_does_not_suppress_other_windows() {
        let guard = WebviewCrashLoopGuard::default();
        let base = Instant::now();

        assert_eq!(guard.decide("main", at(base, 0)), ReloadDecision::Reload);
        assert_eq!(guard.decide("main", at(base, 20)), ReloadDecision::Reload);
        assert_eq!(guard.decide("main", at(base, 20)), ReloadDecision::Suppress);
        assert_eq!(
            guard.decide("ws-secondary", at(base, 20)),
            ReloadDecision::Reload
        );
        assert_eq!(
            guard.decide("browser-123", at(base, 20)),
            ReloadDecision::Reload
        );
    }

    #[test]
    fn expired_labels_are_removed_when_their_history_empties() {
        let guard = WebviewCrashLoopGuard::default();
        let base = Instant::now();

        assert_eq!(
            guard.decide("browser-ephemeral", at(base, 0)),
            ReloadDecision::Reload
        );
        assert!(guard.reloads.lock().contains_key("browser-ephemeral"));

        assert_eq!(guard.decide("main", at(base, 60)), ReloadDecision::Reload);
        let reloads = guard.reloads.lock();
        assert!(!reloads.contains_key("browser-ephemeral"));
        assert_eq!(reloads.len(), 1);
    }

    #[cfg(feature = "desktop")]
    mod desktop {
        use super::*;
        use std::sync::Mutex as StdMutex;
        use tauri::{Listener, Manager};

        type MockApp = tauri::App<tauri::test::MockRuntime>;
        type MockWindow = tauri::WebviewWindow<tauri::test::MockRuntime>;

        fn app_with(labels: &[&str]) -> (MockApp, Vec<MockWindow>) {
            let app = tauri::test::mock_app();
            app.manage(crate::window_registry::WindowRegistry::default());
            app.manage(
                crate::native_terminal::surface_host::NativeTerminalSurfaceHostState::default(),
            );
            let windows = labels
                .iter()
                .map(|label| mock_window(&app, label))
                .collect();
            (app, windows)
        }

        fn mock_window(app: &MockApp, label: &str) -> MockWindow {
            tauri::WebviewWindowBuilder::new(app, label, tauri::WebviewUrl::default())
                .build()
                .expect("mock webview window")
        }

        /// A recovery target that records every call instead of touching a webview.
        #[derive(Default)]
        struct Recorder {
            label: String,
            detached: StdMutex<Vec<String>>,
            reloads: StdMutex<usize>,
        }

        impl Recorder {
            fn new(label: &str) -> Self {
                Self {
                    label: label.to_string(),
                    ..Self::default()
                }
            }
        }

        impl WebviewRecoveryTarget for Recorder {
            fn label(&self) -> &str {
                &self.label
            }

            fn detach_viewers(&self, label: &str) -> Vec<String> {
                self.detached.lock().unwrap().push(label.to_string());
                Vec::new()
            }

            fn end_page(&self) {}

            fn reload(&self) -> Result<(), String> {
                *self.reloads.lock().unwrap() += 1;
                Ok(())
            }
        }

        #[test]
        fn terminating_an_app_window_reloads_without_touching_session_ownership() {
            let (app, windows) = app_with(&["main", "ws-abc"]);
            let registry = app.state::<crate::window_registry::WindowRegistry>();
            registry.set_owner("s-main", "main");
            registry.set_owner("s-abc", "ws-abc");
            let (orphans, orphaned) = std::sync::mpsc::channel();
            windows[1].listen(crate::WINDOW_SESSIONS_ORPHANED_EVENT, move |event| {
                let _ = orphans.send(event.payload().to_owned());
            });

            let decision = handle_web_content_process_terminated(
                windows[0].as_ref(),
                &WebviewCrashLoopGuard::default(),
                Instant::now(),
            );

            assert_eq!(decision, ReloadDecision::Reload);
            assert_eq!(registry.owner("s-main").as_deref(), Some("main"));
            assert_eq!(registry.owner("s-abc").as_deref(), Some("ws-abc"));
            assert!(
                orphaned.try_recv().is_err(),
                "a webview reload never orphans sessions"
            );
        }

        #[test]
        fn an_app_window_reload_detaches_viewers_for_its_own_label() {
            let target = Recorder::new("ws-abc");
            let decision =
                recover_webview(&target, &WebviewCrashLoopGuard::default(), Instant::now());

            assert_eq!(decision, ReloadDecision::Reload);
            assert_eq!(*target.detached.lock().unwrap(), vec!["ws-abc".to_string()]);
            assert_eq!(*target.reloads.lock().unwrap(), 1);
        }

        #[test]
        fn a_guest_webview_reload_leaves_app_viewers_alone() {
            let (app, windows) = app_with(&["main"]);
            let registry = app.state::<crate::window_registry::WindowRegistry>();
            registry.set_owner("s-main", "main");
            // A guest is a CHILD webview of an app window, exactly like the browser panes.
            let guest = windows[0]
                .as_ref()
                .window()
                .add_child(
                    tauri::WebviewBuilder::new("browser-123", tauri::WebviewUrl::default()),
                    tauri::LogicalPosition::new(0.0, 0.0),
                    tauri::LogicalSize::new(400.0, 300.0),
                )
                .expect("guest child webview");

            let decision = handle_web_content_process_terminated(
                &guest,
                &WebviewCrashLoopGuard::default(),
                Instant::now(),
            );

            assert_eq!(decision, ReloadDecision::Reload);
            assert_eq!(registry.owner("s-main").as_deref(), Some("main"));
            assert!(LiveWebview(&guest).detach_viewers("browser-123").is_empty());
        }

        #[cfg(feature = "remote-desktop")]
        #[test]
        fn a_crash_ends_only_its_own_windows_remote_desktop_page_even_when_it_stays_blank() {
            let (app, windows) = app_with(&["main", "ws-abc"]);
            app.manage(crate::ipc::remote_desktop::RemoteDesktopState::default());
            let state = app.state::<crate::ipc::remote_desktop::RemoteDesktopState>();
            let guest = windows[0]
                .as_ref()
                .window()
                .add_child(
                    tauri::WebviewBuilder::new("browser-123", tauri::WebviewUrl::default()),
                    tauri::LogicalPosition::new(0.0, 0.0),
                    tauri::LogicalSize::new(400.0, 300.0),
                )
                .expect("guest child webview");
            let guard = WebviewCrashLoopGuard::default();
            let now = Instant::now();
            let decisions = [(); 3].map(|()| {
                let before = state.page("main");
                let decision =
                    handle_web_content_process_terminated(windows[0].as_ref(), &guard, now);
                assert_ne!(state.page("main"), before, "{decision:?}");
                decision
            });
            assert_eq!(decisions[2], ReloadDecision::Suppress);

            let main = state.page("main");
            handle_web_content_process_terminated(&guest, &guard, now);
            assert_eq!(state.page("main"), main);
            assert_eq!(state.page("ws-abc").generation, 0);
        }

        #[cfg(feature = "remote-desktop")]
        #[test]
        fn a_page_load_ends_only_its_own_windows_remote_desktop_page() {
            use tauri::webview::PageLoadEvent;

            // The hooks bring the state the commands need; an app without them has none.
            let app = tauri::test::mock_builder()
                .plugin(remote_desktop_pages())
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .expect("mock app");
            let state = app.state::<crate::ipc::remote_desktop::RemoteDesktopState>();
            let main = mock_window(&app, "main");
            mock_window(&app, "ws-abc");
            let guest = main
                .as_ref()
                .window()
                .add_child(
                    tauri::WebviewBuilder::new("browser-123", tauri::WebviewUrl::default()),
                    tauri::LogicalPosition::new(0.0, 0.0),
                    tauri::LogicalSize::new(400.0, 300.0),
                )
                .expect("guest child webview");
            let first = state.page("main");

            page_load_changed(&guest, PageLoadEvent::Started);
            page_load_changed(main.as_ref(), PageLoadEvent::Finished);
            assert_eq!(state.page("main"), first);

            page_load_changed(main.as_ref(), PageLoadEvent::Started);
            assert_ne!(state.page("main"), first);
            assert_eq!(state.page("ws-abc").generation, 0);
        }

        #[tokio::test]
        async fn a_lost_page_ends_only_its_own_windows_paired_browser_streams() {
            use tauri::webview::PageLoadEvent;
            use tokio::sync::mpsc;

            let (app, windows) = app_with(&["main", "ws-abc"]);
            app.manage(crate::ipc::paired_browser::PairedBrowserStreams::default());
            let streams = app.state::<crate::ipc::paired_browser::PairedBrowserStreams>();
            let open = |label: &str| {
                let (outgoing, to_host) = mpsc::channel(1);
                let (from_host, incoming) = mpsc::channel(1);
                let messages = crate::daemon::PairedBrowserMessages { outgoing, incoming };
                streams
                    .open(
                        streams.page(label),
                        messages,
                        tauri::ipc::Channel::new(|_| Ok(())),
                    )
                    .expect("stream");
                (to_host, from_host)
            };
            let (mut elsewhere, _elsewhere_from_host) = open("ws-abc");

            let (mut reloaded, _from_host) = open("main");
            page_load_changed(windows[0].as_ref(), PageLoadEvent::Finished);
            assert_eq!(reloaded.try_recv(), Err(mpsc::error::TryRecvError::Empty));
            page_load_changed(windows[0].as_ref(), PageLoadEvent::Started);
            assert_eq!(
                reloaded.try_recv(),
                Err(mpsc::error::TryRecvError::Disconnected)
            );

            let (mut crashed, _from_host) = open("main");
            handle_web_content_process_terminated(
                windows[0].as_ref(),
                &WebviewCrashLoopGuard::default(),
                Instant::now(),
            );
            assert_eq!(
                crashed.try_recv(),
                Err(mpsc::error::TryRecvError::Disconnected)
            );
            assert_eq!(elsewhere.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        }

        #[test]
        fn a_suppressed_label_neither_detaches_nor_reloads() {
            let guard = WebviewCrashLoopGuard::default();
            let now = Instant::now();
            assert_eq!(guard.decide("main", now), ReloadDecision::Reload);
            assert_eq!(guard.decide("main", now), ReloadDecision::Reload);
            let target = Recorder::new("main");

            let decision = recover_webview(&target, &guard, now);

            assert_eq!(decision, ReloadDecision::Suppress);
            let detached = target.detached.lock().unwrap().clone();
            assert!(detached.is_empty(), "{detached:?}");
            assert_eq!(*target.reloads.lock().unwrap(), 0);
        }
    }
}
