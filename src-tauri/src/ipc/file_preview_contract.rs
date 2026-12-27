//! Thin desktop adapter over [`ferryx_file_preview::contract`].
//!
//! Pure wire DTOs, error reasons, admission policy, and passive-document checks
//! live in `crates/ferryx-file-preview/src/contract.rs`.

use crate::ipc::error::IpcError;
pub use ferryx_file_preview::contract::{
    admit_session_cwd, admit_session_cwd_admission, ensure_remote_cache_launchable,
    is_fetched_remote_file, is_passive_document, limits, preview_error, FilePreviewChildAsset,
    FilePreviewEncoding, FilePreviewErrorReason, FilePreviewKind, FilePreviewPayload,
    FilePreviewResolved, FilePreviewTarget, SessionCwdAdmission,
};
use std::path::PathBuf;
use std::sync::Arc;

/// Resolves the live working directory of a LOCAL backend terminal session and
/// refreshes the desktop terminal cwd cache on success.
pub async fn resolve_local_session_cwd(
    daemon_client: Option<&Arc<crate::daemon::DaemonClient>>,
    session_id: &str,
) -> Result<Option<PathBuf>, IpcError> {
    ferryx_file_preview::contract::resolve_local_session_cwd(
        daemon_client,
        session_id,
        crate::ipc::terminal::update_cached_cwd,
    )
    .await
}

/// `app_cache_dir()/remote-files`, the only absolute location a remote session
/// may open locally. `None` when the cache directory cannot be resolved.
pub fn app_remote_files_root<R: tauri::Runtime>(app: &impl tauri::Manager<R>) -> Option<PathBuf> {
    app.path()
        .app_cache_dir()
        .ok()
        .map(|cache_root| crate::ipc::remote_file::remote_files_root(&cache_root))
}

#[cfg(test)]
#[path = "file_preview_contract_tests.rs"]
mod file_preview_contract_tests;
