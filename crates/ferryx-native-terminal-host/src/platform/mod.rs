//! Platform-specific compositor targets for native terminal rendering.

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "windows")]
pub mod windows_focus;

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(target_os = "linux")]
mod wayland_child;

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub mod fallback;

use std::sync::Arc;
use tauri::{Runtime, Window};

use crate::composition::{
    LogicalBounds, PlatformCompositorDescriptor, SurfacePresentationGeometry,
};
use crate::error::NativeTerminalError;

#[cfg(target_os = "macos")]
pub use macos::NativeChildViewHandle;

#[cfg(target_os = "windows")]
pub use windows::NativeChildViewHandle;

#[cfg(target_os = "windows")]
pub use windows_focus::{
    install_windows_terminal_focus_monitor, uninstall_windows_terminal_focus_monitor,
};

#[cfg(target_os = "linux")]
pub use linux::NativeChildViewHandle;

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub use fallback::NativeChildViewHandle;

/// Draws a surface again after the system started to show it and has no pixels of it.
pub type ExposedHandler = Arc<dyn Fn() + Send + Sync>;

/// Platform-agnostic compositor target wrapping platform-specific child view handles.
pub struct PlatformCompositorTarget {
    #[cfg(target_os = "macos")]
    inner: macos::MacosCompositorTarget,
    #[cfg(target_os = "windows")]
    inner: windows::WindowsCompositorTarget,
    #[cfg(target_os = "linux")]
    inner: linux::LinuxCompositorTarget,
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    inner: fallback::FallbackCompositorTarget,
}

impl PlatformCompositorTarget {
    /// Creates and attaches the platform compositor target for the given window.
    pub fn new<R: Runtime>(window: &Window<R>) -> Result<Self, NativeTerminalError> {
        #[cfg(target_os = "macos")]
        {
            let inner = macos::MacosCompositorTarget::new(window)?;
            Ok(Self { inner })
        }
        #[cfg(target_os = "windows")]
        {
            let inner = windows::WindowsCompositorTarget::new(window)?;
            Ok(Self { inner })
        }
        #[cfg(target_os = "linux")]
        {
            let inner = linux::LinuxCompositorTarget::new(window)?;
            Ok(Self { inner })
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        {
            let inner = fallback::FallbackCompositorTarget::new(window)?;
            Ok(Self { inner })
        }
    }

    /// Returns the target descriptor for this platform compositor target.
    pub fn descriptor(&self) -> PlatformCompositorDescriptor {
        self.inner.descriptor()
    }

    pub fn presentation_geometry(&self) -> SurfacePresentationGeometry {
        #[cfg(target_os = "linux")]
        if self.inner.uses_wayland_subsurface() {
            return SurfacePresentationGeometry::WaylandSubsurface;
        }
        SurfacePresentationGeometry::Default
    }

    /// Sets the child view frame to match the active terminal viewport in platform coordinates.
    pub fn update_viewport(&self, bounds: Option<LogicalBounds>) {
        self.inner.update_viewport(bounds);
    }

    /// Reveals the compositor target after a frame has been presented successfully.
    ///
    /// Every child-view platform creates its surface hidden so the compositor never shows
    /// an unconfigured swapchain. Returns true when showing the surface lost that frame, which
    /// only an X11 child does.
    pub fn reveal_after_present(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.inner.reveal()
        }
        #[cfg(not(target_os = "linux"))]
        {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            self.inner.reveal();
            false
        }
    }

    /// Sets what to do when the surface, already revealed, is shown again without its pixels. Only
    /// an X11 child loses them, when the window around it was hidden or minimized.
    pub fn on_exposed(&self, redraw: impl FnOnce() -> ExposedHandler) {
        #[cfg(target_os = "linux")]
        self.inner.on_exposed(redraw);
        #[cfg(not(target_os = "linux"))]
        let _ = redraw;
    }

    /// Restores the hosting WKWebView as the window's first responder on macOS.
    pub fn restore_first_responder<R: Runtime>(&self, _window: &Window<R>) {
        #[cfg(target_os = "macos")]
        self.inner.restore_webview_first_responder(_window);
    }

    /// Returns the raw-window-handle target for wgpu surface creation.
    pub fn surface_target(&self) -> Arc<NativeChildViewHandle> {
        self.inner.surface_target()
    }

    /// Raw pointer of a platform-owned render layer, when the platform provides one.
    ///
    /// `Some` on macOS, where the terminal owns its CAMetalLayer and wgpu should wrap it
    /// directly instead of creating an observer layer against the view's backing layer.
    pub fn surface_layer_ptr(&self) -> Option<*mut std::ffi::c_void> {
        #[cfg(target_os = "macos")]
        {
            Some(self.inner.surface_layer_ptr())
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }
}
