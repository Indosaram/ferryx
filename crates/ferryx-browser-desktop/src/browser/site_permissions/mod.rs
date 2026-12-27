//! The app's side of site permissions: the prompt handlers and each engine's permission hooks.
//! The store and the request broker are in `ferryx_browser::browser::site_permissions`.

pub use ferryx_browser::browser::site_permissions::*;

mod app;
pub use app::*;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;
