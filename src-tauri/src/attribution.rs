//! Commit-to-session attribution re-exported from [`ferryx_worktree::attribution`], plus the
//! desktop Tauri command wrapper.

pub use ferryx_worktree::attribution::*;

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_attribution_why(
    repo: String,
    sha: String,
) -> Result<WhyReport, ferryx_foundation::ipc_error::IpcError> {
    use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
    use std::ffi::OsStr;
    use std::path::Path;
    ferryx_foundation::blocking::run_blocking(move || {
        let data = crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
            .ok_or_else(|| {
                IpcError::new(IpcErrorCode::IoError, "Ferryx data directory unavailable")
            })?;
        why(
            OsStr::new("git"),
            Path::new(&repo),
            &sha,
            &companion_state_path(&data),
            DEFAULT_WINDOW_MS,
        )
        .map_err(|error| {
            let code = match error {
                WhyError::NotFound(_) => IpcErrorCode::NotFound,
                WhyError::InvalidRequest(_) => IpcErrorCode::InvalidRequest,
                WhyError::NotAGitRepository(_) => IpcErrorCode::NotAGitRepository,
                WhyError::Git(_) => IpcErrorCode::GitError,
                WhyError::State(_) => IpcErrorCode::InternalError,
            };
            IpcError::new(code, error.to_string())
        })
    })
    .await
}
