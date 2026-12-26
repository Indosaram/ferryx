//! Thin Tauri command adapter for the browser password vault (`ferryx_browser_desktop::ipc_browser_vault`).

use std::sync::Arc;

use tauri::{AppHandle, State};

use crate::browser::vault::VaultItemSummary;
use crate::browser::BrowserManager;
use crate::ipc::error::IpcError;

pub(crate) use ferryx_browser_desktop::ipc_browser_vault::{
    app_vault, fill_chromium, forget_browser, handle_form_submitted, vault_error, with_store,
    AppVault,
};
pub use ferryx_browser_desktop::ipc_browser_vault::{
    generator_options, GeneratedPassword, GeneratorRequest, VaultStatus, VAULT_CORRUPTED,
    VAULT_MIGRATION_FAILED, VAULT_NOT_FOUND, VAULT_PRESENCE_REFUSED, VAULT_PROMPT_EXPIRED,
    VAULT_REAUTH_FAILED, VAULT_UNAVAILABLE,
};

#[tauri::command]
pub async fn cmd_browser_vault_status<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<VaultStatus, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_vault::cmd_browser_vault_status(app).await
}

#[tauri::command]
pub async fn cmd_browser_vault_list<R: tauri::Runtime>(
    app: AppHandle<R>,
    query: Option<String>,
) -> Result<Vec<VaultItemSummary>, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_vault::cmd_browser_vault_list(app, query).await
}

#[tauri::command]
pub async fn cmd_browser_vault_reveal<R: tauri::Runtime>(
    app: AppHandle<R>,
    id: String,
) -> Result<String, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_vault::cmd_browser_vault_reveal(app, id).await
}

#[tauri::command]
pub async fn cmd_browser_vault_update<R: tauri::Runtime>(
    app: AppHandle<R>,
    id: String,
    username: String,
    password: Option<String>,
) -> Result<VaultItemSummary, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_vault::cmd_browser_vault_update(app, id, username, password)
        .await
}

#[tauri::command]
pub async fn cmd_browser_vault_delete<R: tauri::Runtime>(
    app: AppHandle<R>,
    id: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_vault::cmd_browser_vault_delete(app, id).await
}

#[tauri::command]
pub async fn cmd_browser_vault_generate(
    options: Option<GeneratorRequest>,
) -> Result<GeneratedPassword, IpcError> {
    ferryx_browser_desktop::ipc_browser_vault::cmd_browser_vault_generate(options).await
}

#[tauri::command]
pub async fn cmd_browser_vault_matches<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<Vec<VaultItemSummary>, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_vault::cmd_browser_vault_matches(app, manager, browser_id)
        .await
}

#[tauri::command]
pub async fn cmd_browser_vault_fill<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    id: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_vault::cmd_browser_vault_fill(app, manager, browser_id, id)
        .await
}

#[tauri::command]
pub async fn cmd_browser_vault_save_pending<R: tauri::Runtime>(
    app: AppHandle<R>,
    prompt_id: String,
) -> Result<VaultItemSummary, IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_vault::cmd_browser_vault_save_pending(app, prompt_id).await
}

#[tauri::command]
pub async fn cmd_browser_vault_dismiss_pending<R: tauri::Runtime>(
    app: AppHandle<R>,
    prompt_id: String,
) -> Result<(), IpcError> {
    crate::browser::desktop_hooks::ensure_installed();
    ferryx_browser_desktop::ipc_browser_vault::cmd_browser_vault_dismiss_pending(app, prompt_id)
        .await
}
