//! Pure cwd-plausibility and paired-host startup mapping helpers shared by
//! `daemon::session_service` and `src-tauri/src/ipc/terminal.rs`.
//!
//! Single source of truth lives in `ferryx_terminal_runtime::ipc_terminal`.

pub use ferryx_terminal_runtime::ipc_terminal::{
    is_plausible_absolute_cwd, is_plausible_session_cwd_text, map_remote_agent_launch_error,
    paired_remote_startup, paired_resume_startup, terminal_agent_launch_to_machine_startup,
};
