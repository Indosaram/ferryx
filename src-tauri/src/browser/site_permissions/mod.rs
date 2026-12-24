//! The app's side of site permissions: the prompt commands and each engine's permission hooks.
//! The store and the request broker are in `ferryx_browser::browser::site_permissions`.

pub use ferryx_browser::browser::site_permissions::*;

#[cfg(feature = "desktop")]
mod app;
#[cfg(feature = "desktop")]
pub use app::*;
#[cfg(all(feature = "desktop", target_os = "linux"))]
pub mod linux;
#[cfg(all(feature = "desktop", target_os = "macos"))]
pub mod macos;
#[cfg(all(feature = "desktop", target_os = "windows"))]
pub mod windows;

