//! The backend's terminal layer. Core PTY/hub logic lives in `ferryx-terminal`, runtime orchestration
//! in `ferryx-terminal-runtime`, and the daemon-coupled `TerminalService` wrapper / QA liveness
//! harness in `ferryx-daemon`. This module re-exports the complete `terminal::*` surface and keeps
//! the staying `remote_status_key` and `screen_mirror_grid_tests` suites.

#[cfg(feature = "local-split-qa")]
pub use ferryx_daemon::terminal::{qa_liveness, run_exact_pid_probe};
pub mod remote_status_key;
pub use ferryx_daemon::terminal::{paired_startup, service};

pub(crate) use ferryx_terminal_runtime::{continue_startup, resume_cwd};
pub use ferryx_terminal_runtime::{
    launch_startup, manual_ssh, paired_daemon, paired_runtime, remote,
};

#[cfg(windows)]
pub use ferryx_terminal::install_ownership_verifier;
pub use ferryx_terminal::{
    admission_store, output_hub, preferences, program_status, program_status_ingest, protocol_dto,
    pty, screen_mirror, scrollback_budget, session, shell, spawn_env, suspension, PtyError,
};
pub(crate) use ferryx_terminal::{foreground, metrics};

pub use output_hub::*;
pub use preferences::*;
pub use protocol_dto::*;
pub use pty::*;
pub use scrollback_budget::*;
pub use service::*;
pub use session::*;
pub use shell::*;
pub use suspension::{
    classify_stop_source, resume_owned, stop_for_owned_suspension, ActuationReceipt, StopGuarantee,
    SuspensionError, SuspensionSource, SuspensionTarget,
};

#[cfg(test)]
mod screen_mirror_grid_tests;
