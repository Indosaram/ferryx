#![recursion_limit = "512"]
//! Tauri native terminal surface host, platform child compositors, and surface adapter.
//!
//! Sits above `ferryx-native-vt` and `ferryx-native-terminal` (keeping both Tauri-free and
//! backend-free) and is re-exported at `ferryx_lib::native_terminal::*` behind
//! `#[cfg(feature = "native-terminal")]`.

// Keep internal module paths used by platform/surface_host/surface_adapter resolving identically.
pub(crate) use ferryx_native_vt::{
    bell, color, compression, cursor, engine, error, snapshot, terminal, thread_ownership,
};

pub use ferryx_native_terminal::{
    child_surface, composition, focus_gesture, input, renderer, scroll, snapshot_slot,
    surface_error, surface_snapshot, wheel,
};
pub use ferryx_native_vt::ScrollViewport;

pub mod clipboard_image;
pub mod hyperlink;
pub mod ipc_native_terminal;
pub mod platform;
#[cfg(feature = "local-split-qa")]
pub mod qa_barrier;
pub mod surface_adapter;
pub mod surface_host;
pub mod surface_shell;
pub mod terminal_grid;
pub mod window_router;

pub use window_router::{
    register_terminal_window_router, TerminalWindowRouter, PRIMARY_WINDOW_LABEL,
    SECONDARY_WINDOW_PREFIX,
};
