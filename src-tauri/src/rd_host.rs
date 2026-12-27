//! Thin `src-tauri` re-export over [`ferryx_cli::rd_host`].

#[cfg(feature = "remote-desktop")]
pub use ferryx_cli::rd_host::*;
