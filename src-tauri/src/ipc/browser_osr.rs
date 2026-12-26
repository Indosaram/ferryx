//! Input for off-screen Chromium tabs (thin Tauri command adapter).
//!
//! Pure protocol types and tests live in `ferryx_browser_host::ipc_browser_pure`.

pub use ferryx_browser_host::ipc_browser_pure::{
    ImeActionInput, KeyActionInput, MouseActionInput, MouseButtonInput, OffscreenInput,
    BROWSER_OSR_CARET_EVENT, BROWSER_OSR_CONTEXT_MENU_EVENT, BROWSER_OSR_CURSOR_EVENT,
};

use crate::ipc::error::IpcError;

/// Sends one input event to an off-screen Chromium tab.
#[tauri::command]
pub async fn cmd_browser_osr_input(
    browser_id: String,
    input: OffscreenInput,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    crate::browser::cef_engine::offscreen_input(input.command(browser_id)).map_err(IpcError::from)
}
