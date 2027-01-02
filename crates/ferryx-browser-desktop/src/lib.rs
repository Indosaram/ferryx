//! Desktop Tauri browser layer for Ferryx.
//!
//! Holds all Tauri-dependent browser modules: trusted guest bridges, native webview
//! screenshots/snapshots/downloads/permissions/dialogs/gestures/hard-reload, desktop agent
//! authority/page/attach/trusted-input/platform capture, Wayland OSR subsurface presentation,
//! OS auth sessions, media controls, and codec fallback.
//!
//! Enabled only under `ferryx`'s `desktop` feature so thin headless `ferryx-cli` builds never
//! pull Tauri or desktop GUI toolkits. The module tree mirrors `src-tauri/src/browser/`.

pub mod browser;
pub mod hooks;
pub mod ipc_browser;
pub mod ipc_browser_cli;
pub mod ipc_browser_engine;
pub mod ipc_browser_extensions;
pub mod ipc_browser_import;
pub mod ipc_browser_library;
pub mod ipc_browser_parity;
pub mod ipc_browser_sync;
pub mod ipc_browser_system;
pub mod ipc_browser_vault;
pub mod ipc_default_browser;
