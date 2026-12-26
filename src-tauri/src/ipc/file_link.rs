//! Thin desktop adapter over [`ferryx_file_preview::file_link`].
//!
//! Pure file-link resolution, editor discovery, WSL/Windows path normalization,
//! and the background pathlink worker live in `crates/ferryx-file-preview/src/file_link.rs`.

#[cfg(feature = "desktop")]
use crate::ipc::error::IpcError;
pub use ferryx_file_preview::file_link::*;

#[cfg(feature = "desktop")]
/// Executes a plan. This is the only function with desktop side effects.
pub fn execute(plan: LaunchPlan) -> Result<(), IpcError> {
    ferryx_file_preview::file_link::execute_with_opener(
        plan,
        crate::ipc::browser::open_system_target,
    )
}

#[cfg(feature = "desktop")]
/// Blocking core of `cmd_open_file_path`: resolve, then launch.
pub fn open_file_link_blocking(
    path: &str,
    cwd: Option<&str>,
    line: Option<u32>,
    col: Option<u32>,
    editor: EditorTarget,
) -> Result<bool, IpcError> {
    ferryx_file_preview::file_link::open_file_link_blocking_with_opener(
        path,
        cwd,
        line,
        col,
        editor,
        crate::ipc::browser::open_system_target,
    )
}

#[cfg(all(test, feature = "desktop"))]
#[path = "file_link_tests.rs"]
mod file_link_tests;
