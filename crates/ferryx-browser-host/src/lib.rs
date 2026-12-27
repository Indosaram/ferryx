//! Headless (non-Tauri) browser host stack for Ferryx.
//!
//! Holds the engine-side browser host logic that runs without Tauri: CEF engine process
//! management, CDP automation, agent authority/policy/pipe/REPL/runtime, encrypted browser sync,
//! browser password vault adapters, remote browser admission/backend/WS/headless/command
//! forwarding, daemon browser command client, and local browser CLI wire types & UDS/TCP client.
//!
//! Desktop webview/window/command adapters stay in `ferryx` (`src-tauri`) and re-export every
//! module here at its canonical path.

pub mod browser;
pub mod browser_cli;
pub mod browser_input;
pub mod daemon_browser_command;
pub mod ipc_browser_pure;
pub mod remote;
pub mod vault_account_mailbox;
pub mod vault_tab_fill;

pub use remote::browser_backend::BoxFuture;
