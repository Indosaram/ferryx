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
