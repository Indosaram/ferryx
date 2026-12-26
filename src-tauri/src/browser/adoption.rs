//! Adoption acknowledgements for CLI-opened browser sessions.
//!
//! Pure types and waiter registry live in `ferryx_browser_host::browser::adoption`;
//! this module keeps only the Tauri command adapter.

pub use ferryx_browser_host::browser::adoption::*;

#[cfg(feature = "desktop")]
use crate::ipc::error::IpcError;

#[cfg(feature = "desktop")]
/// Reports whether the GUI showed the tab for a CLI-opened browser session.
///
/// Returns `false` when no waiter was registered, so the GUI cannot claim credit for a
/// session the CLI never opened.
#[tauri::command]
pub async fn cmd_browser_session_adoption(
    browser_id: String,
    adopted: bool,
    reason: Option<String>,
) -> Result<bool, IpcError> {
    Ok(resolve(
        &browser_id,
        BrowserAdoption {
            adopted: Some(adopted),
            reason,
        },
    ))
}
