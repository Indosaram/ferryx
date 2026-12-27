//! Cross-platform desktop tray icon and summon hotkey commands.
//!
//! Implementation lives in [`ferryx_desktop_notify::tray`]; the `#[tauri::command]` wrappers
//! stay here so `tauri::generate_handler!` resolves them directly.

use ferryx_foundation::ipc_error::IpcError;
use tauri::{AppHandle, Runtime};

pub use ferryx_desktop_notify::tray::*;

/// Tray status for the Settings status line.
#[tauri::command]
pub async fn cmd_tray_status<R: Runtime>(app: AppHandle<R>) -> Result<TrayStatus, IpcError> {
    Ok(tray_status(&app))
}

/// Applies (or clears, with `None`/empty) the global summon hotkey.
#[tauri::command]
pub async fn cmd_global_hotkey_set<R: Runtime>(
    app: AppHandle<R>,
    accelerator: Option<String>,
) -> Result<hotkey::HotkeyRegistrationStatus, IpcError> {
    ferryx_foundation::blocking::run_blocking(move || {
        Ok(hotkey::apply_summon_hotkey(&app, accelerator.as_deref()))
    })
    .await
}
