//! Adoption acknowledgements for CLI-opened browser sessions.
//!
//! Pure types and waiter registry live in `ferryx_browser_host::browser::adoption`.

pub use ferryx_browser_host::browser::adoption::*;

use ferryx_foundation::ipc_error::IpcError;

/// Reports whether the GUI showed the tab for a CLI-opened browser session.
///
/// Returns `false` when no waiter was registered, so the GUI cannot claim credit for a
/// session the CLI never opened.
pub fn session_adoption(
    browser_id: &str,
    adopted: bool,
    reason: Option<String>,
) -> Result<bool, IpcError> {
    Ok(resolve(
        browser_id,
        BrowserAdoption {
            adopted: Some(adopted),
            reason,
        },
    ))
}
