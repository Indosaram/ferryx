//! Thin Tauri command shims for "Open with" and webview printing; discovery,
//! launch, and pure unit tests live in [`ferryx_file_preview::open_with`].

use crate::ipc::error::IpcError;
pub use ferryx_file_preview::open_with::*;

#[tauri::command]
pub async fn cmd_file_open_with_apps<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    path: String,
) -> Result<OpenWithApps, IpcError> {
    crate::ipc::file_preview::ensure_trusted_window_with(
        webview.label(),
        crate::window_registry::is_app_window_label,
    )?;
    crate::ipc::run_blocking(move || ferryx_file_preview::open_with::list_open_with_apps(&path))
        .await
}

#[tauri::command]
pub async fn cmd_file_open_with<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    path: String,
    app_id: String,
) -> Result<(), IpcError> {
    crate::ipc::file_preview::ensure_trusted_window_with(
        webview.label(),
        crate::window_registry::is_app_window_label,
    )?;
    let remote_files_root = crate::ipc::file_preview_contract::app_remote_files_root(&webview);
    crate::ipc::run_blocking(move || {
        ferryx_file_preview::open_with::open_with_app(&path, &app_id, remote_files_root.as_deref())
    })
    .await
}

#[tauri::command]
pub async fn cmd_webview_print<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
) -> Result<bool, IpcError> {
    print_completion::print(webview).await
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "file_print_completion.rs"]
mod print_completion;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod print_completion {
    pub async fn print<R: tauri::Runtime>(
        webview: tauri::Webview<R>,
    ) -> Result<bool, super::IpcError> {
        webview
            .print()
            .map(|()| false)
            .map_err(|e| super::IpcError::internal(e.to_string()))
    }
}
