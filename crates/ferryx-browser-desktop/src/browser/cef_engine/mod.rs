//! Desktop Chromium (CEF) engine shim.
//!
//! All headless engine process management, line protocol, challenges, headless OSR and system
//! commands live in `ferryx_browser_host::browser::cef_engine`. This module re-exports them and
//! mounts the desktop-only window adapters (`wayland_osr`, `linux` X11/Wayland parent helpers,
//! `macos` NSWindow helper).

pub use ferryx_browser_host::browser::cef_engine::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
pub mod wayland_osr;

#[cfg(target_os = "linux")]
pub use linux::{engine_parent, parent_xid, take_x_focus, OffscreenUnavailable};
#[cfg(target_os = "macos")]
pub use macos::window_number;

#[cfg(target_os = "linux")]
struct WaylandOsrHooks;

#[cfg(target_os = "linux")]
impl OsrSurfaceHooks for WaylandOsrHooks {
    fn set_buffer(
        &self,
        tab: &str,
        generation: u32,
        layout: ferryx_browser_engine_protocol::osr::BufferLayout,
        path: &str,
    ) {
        let _ = wayland_osr::set_buffer(tab, generation, layout, path);
    }

    fn present(
        &self,
        tab: &str,
        generation: u32,
        slot: u32,
        damage: &[ferryx_browser_engine_protocol::Rect],
    ) -> bool {
        wayland_osr::present(tab, generation, slot, damage)
    }

    fn set_visible(&self, browser_id: &str, visible: bool) {
        wayland_osr::set_visible(browser_id, visible);
    }

    fn forget(&self, browser_id: &str) {
        wayland_osr::forget(browser_id);
    }
}

#[cfg(target_os = "linux")]
static WAYLAND_OSR_HOOKS: WaylandOsrHooks = WaylandOsrHooks;

/// Wires `wayland_osr` into `ferryx_browser_host::browser::cef_engine` on first Wayland OSR use.
#[cfg(target_os = "linux")]
pub(super) fn ensure_wayland_osr_hooks() {
    register_osr_surface_hooks(&WAYLAND_OSR_HOOKS);
}
