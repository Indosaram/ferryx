//! The window system as the terminal surface host sees it. `surface_host` reaches windows and the
//! application only through these traits; `surface_adapter` implements them for Tauri.

use std::fmt::Display;
use std::future::Future;

use serde::Serialize;

use super::error::NativeTerminalError;
use super::platform::PlatformCompositorTarget;

/// The application that owns the windows presenting terminal sessions.
pub trait SurfaceApp: Clone + Send + Sync + 'static {
    type Window: SurfaceWindow<App = Self>;
    type EmitError: Display;

    /// The window labelled `label`, when it is open.
    fn window(&self, label: &str) -> Option<Self::Window>;
    /// The window that a session's scheduled frames are rendered for.
    fn window_for_session(&self, session_id: &str) -> Option<Self::Window>;
    /// Notes that window `label` presents `session_id`, so the session's events reach it.
    fn record_viewer(&self, session_id: &str, label: &str);
    /// Emits a session-scoped event to every window presenting the session.
    fn emit_to_session_owner<P: Serialize + Clone>(
        &self,
        session_id: &str,
        event: &str,
        payload: P,
    ) -> Result<(), Self::EmitError>;
}

/// One window that can host a terminal compositor surface.
pub trait SurfaceWindow: Clone + Send + Sync + 'static {
    type App: SurfaceApp<Window = Self>;
    type DispatchError: Display;

    fn app(&self) -> &Self::App;
    fn label(&self) -> &str;
    /// Runs `task` on the UI thread that owns the native views.
    fn dispatch_render(
        &self,
        task: impl FnOnce() + Send + 'static,
    ) -> Result<(), Self::DispatchError>;
    /// Runs `future` on the shell's async runtime.
    fn spawn(future: impl Future<Output = ()> + Send + 'static);
    /// [`Self::spawn`] for a deferred render of this window, so the shell can observe it.
    fn spawn_render(&self, future: impl Future<Output = ()> + Send + 'static);
    /// Creates the platform compositor child view inside this window.
    fn compositor_target(&self) -> Result<PlatformCompositorTarget, NativeTerminalError>;
    /// Hands keyboard focus back to the window's webview after `target` was revealed.
    fn restore_first_responder(&self, target: &PlatformCompositorTarget);
}
