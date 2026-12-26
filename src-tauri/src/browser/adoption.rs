//! Adoption acknowledgements for CLI-opened browser sessions.
//!
//! Pure types and waiter registry live in `ferryx_browser_host::browser::adoption`;
//! desktop logic lives in `ferryx_browser_desktop::browser::adoption`.

pub use ferryx_browser_host::browser::adoption::*;

#[cfg(feature = "desktop")]
use crate::ipc::error::IpcError;

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_browser_session_adoption(
    browser_id: String,
    adopted: bool,
    reason: Option<String>,
) -> Result<bool, IpcError> {
    ferryx_browser_desktop::browser::adoption::session_adoption(&browser_id, adopted, reason)
}
