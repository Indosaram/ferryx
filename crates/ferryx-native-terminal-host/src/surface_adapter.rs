//! Tauri implementation of the surface host's window seam (`surface_shell`).

use std::future::Future;

use serde::Serialize;
use tauri::{AppHandle, Manager, Runtime, Window};

use crate::window_router::{emit_to_session_owner, record_viewer, window_for_session};

use super::error::NativeTerminalError;
use super::platform::PlatformCompositorTarget;
use super::surface_shell::{SurfaceApp, SurfaceWindow};

impl<R: Runtime> SurfaceApp for AppHandle<R> {
    type Window = Window<R>;
    type EmitError = tauri::Error;

    fn window(&self, label: &str) -> Option<Window<R>> {
        self.get_window(label)
    }

    fn window_for_session(&self, session_id: &str) -> Option<Window<R>> {
        window_for_session(self, session_id)
    }

    fn record_viewer(&self, session_id: &str, label: &str) {
        record_viewer(self, session_id, label);
    }

    fn emit_to_session_owner<P: Serialize + Clone>(
        &self,
        session_id: &str,
        event: &str,
        payload: P,
    ) -> tauri::Result<()> {
        emit_to_session_owner(self, session_id, event, payload)
    }
}

impl<R: Runtime> SurfaceWindow for Window<R> {
    type App = AppHandle<R>;
    type DispatchError = tauri::Error;

    fn app(&self) -> &AppHandle<R> {
        self.app_handle()
    }

    fn label(&self) -> &str {
        Window::label(self)
    }

    fn dispatch_render(&self, task: impl FnOnce() + Send + 'static) -> tauri::Result<()> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(dispatch) = self.try_state::<RenderDispatch>() {
            dispatch
                .dispatch_windows
                .lock()
                .push(Window::label(self).to_string());
            dispatch.submit(Box::new(task));
            return Ok(());
        }
        self.run_on_main_thread(task)
    }

    fn spawn(future: impl Future<Output = ()> + Send + 'static) {
        let _task = tauri::async_runtime::spawn(future);
    }

    fn spawn_render(&self, future: impl Future<Output = ()> + Send + 'static) {
        let _task = tauri::async_runtime::spawn(future);
        #[cfg(any(test, feature = "test-support"))]
        if let Some(dispatch) = self.try_state::<RenderDispatch>() {
            dispatch.submissions.lock().push(_task);
        }
    }

    fn compositor_target(&self) -> Result<PlatformCompositorTarget, NativeTerminalError> {
        PlatformCompositorTarget::new(self)
    }

    fn restore_first_responder(&self, target: &PlatformCompositorTarget) {
        target.restore_first_responder(self);
    }
}

pub fn dispatch_main_thread_receipt<R: Runtime>(
    window: &Window<R>,
    task: impl FnOnce() + Send + 'static,
) -> tauri::Result<()> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(dispatch) = window.try_state::<RenderDispatch>() {
        dispatch
            .dispatch_windows
            .lock()
            .push(window.label().to_string());
        dispatch.submit_receipt(Box::new(task));
        return Ok(());
    }
    window.run_on_main_thread(task)
}

#[cfg(any(test, feature = "test-support"))]
pub type RenderTask = Box<dyn FnOnce() + Send>;

/// Test seam: a window whose app manages this records main-thread dispatches and deferred
/// renders instead of running them.
#[cfg(any(test, feature = "test-support"))]
pub struct RenderDispatch {
    pub sender: tokio::sync::mpsc::UnboundedSender<RenderTask>,
    pub owner_thread: std::thread::ThreadId,
    pub require_deferred: std::sync::atomic::AtomicBool,
    pub submissions: parking_lot::Mutex<Vec<tauri::async_runtime::JoinHandle<()>>>,
    /// Label of the window each main-thread render was dispatched on.
    pub dispatch_windows: parking_lot::Mutex<Vec<String>>,
}

#[cfg(any(test, feature = "test-support"))]
impl RenderDispatch {
    pub fn submit(&self, task: RenderTask) {
        if self
            .require_deferred
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            assert_ne!(
                std::thread::current().id(),
                self.owner_thread,
                "retry dispatch must cross the production off-thread boundary, not recurse inline"
            );
        }
        self.sender.send(task).expect("dispatch receiver alive");
    }

    pub fn submit_receipt(&self, task: RenderTask) {
        self.sender.send(task).expect("dispatch receiver alive");
    }
}
