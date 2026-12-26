//! Thin Tauri IPC commands forwarding browser registry reads and intent ops to the daemon
//! (`browserRegistryV1`).
//!
//! When connected to an older daemon without `browserRegistryV1` (or when no `DaemonClient` is
//! managed), these commands return a structured `DAEMON_UPGRADE_REQUIRED` error so the frontend
//! falls back cleanly to its local store unchanged.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use tauri::{AppHandle, Manager};

use crate::browser::data_paths::app_data_root;
use crate::browser::profile_lock::is_safe_profile_dir_segment;
use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{
    BrowserRegistryApplyResult, BrowserRegistryOp, BrowserRegistrySnapshot,
};
use crate::ipc::error::{IpcError, IpcErrorCode};

fn require_daemon_client<R: tauri::Runtime>(
    app: &AppHandle<R>,
) -> Result<Arc<DaemonClient>, IpcError> {
    app.try_state::<Arc<DaemonClient>>()
        .map(|state| Arc::clone(state.inner()))
        .ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::DaemonUpgradeRequired,
                "Running background service does not support browserRegistryV1; restart Ferryx to upgrade.",
            )
        })
}

/// Lists existing local Chromium / system-webview profile directory names on this machine so
/// one-time import can disambiguate local duplicate profile names before the first push.
pub(crate) fn collect_local_profile_dirs(data_root: &Path) -> Vec<String> {
    let mut dirs = BTreeSet::new();
    for subdir in ["browser-cef", "browser-profiles"] {
        let root = data_root.join(subdir);
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(segment) = name.to_str() else {
                continue;
            };
            if segment.eq_ignore_ascii_case("private") || !is_safe_profile_dir_segment(segment) {
                continue;
            }
            dirs.insert(segment.to_string());
        }
    }
    if data_root.join("webview").is_dir() {
        dirs.insert("default".to_string());
    }
    dirs.into_iter().collect()
}

/// Reads the daemon-owned browser registry snapshot (`browserRegistryV1`).
#[tauri::command]
pub async fn cmd_browser_registry_get<R: tauri::Runtime>(
    app: AppHandle<R>,
    since: Option<u64>,
) -> Result<BrowserRegistrySnapshot, IpcError> {
    let client = require_daemon_client(&app)?;
    client.browser_registry_get(since).await
}

/// Applies intent ops atomically to the daemon-owned browser registry (`browserRegistryV1`).
#[tauri::command]
pub async fn cmd_browser_registry_apply<R: tauri::Runtime>(
    app: AppHandle<R>,
    ops: Vec<BrowserRegistryOp>,
    base_revision: Option<u64>,
) -> Result<BrowserRegistryApplyResult, IpcError> {
    let client = require_daemon_client(&app)?;
    client.browser_registry_apply(ops, base_revision).await
}

/// Lists local profile directory ids present on disk on this machine (excluding `"private"`).
#[tauri::command]
pub async fn cmd_browser_registry_local_profile_dirs<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<Vec<String>, IpcError> {
    let root =
        app_data_root(&app).map_err(|error| IpcError::new(IpcErrorCode::IoError, error))?;
    crate::ipc::run_blocking(move || Ok(collect_local_profile_dirs(&root))).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_local_profile_dirs_discovers_cef_and_system_dirs_and_skips_private() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("browser-cef").join("default")).unwrap();
        fs::create_dir_all(dir.path().join("browser-cef").join("work")).unwrap();
        fs::create_dir_all(dir.path().join("browser-cef").join("private")).unwrap();
        fs::create_dir_all(dir.path().join("browser-profiles").join("qa")).unwrap();
        fs::create_dir_all(dir.path().join("browser-profiles").join(".hidden")).unwrap();
        fs::write(dir.path().join("browser-cef").join("not-a-dir"), b"x").unwrap();

        let found = collect_local_profile_dirs(dir.path());
        assert_eq!(found, vec!["default", "qa", "work"]);
    }
}
