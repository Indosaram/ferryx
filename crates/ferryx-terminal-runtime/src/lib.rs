//! The terminal runtime layer above `ferryx-terminal`, `ferryx-daemon-client`, `ferryx-ssh`,
//! `ferryx-worktree`, and `ferryx-paired-host-runtime`: session service, remote SSH runtime,
//! paired-host daemon proxy and runtime, agent launch/continue/resume CWD startup policies, and
//! manual SSH foreground detection.

pub mod continue_startup;
pub mod ipc_terminal;
pub mod launch_startup;
pub mod manual_ssh;
pub mod paired_daemon;
pub mod paired_runtime;
pub mod remote;
pub mod remote_backend;
pub mod resume_cwd;
pub mod service;
pub mod spawn_orchestrator;

pub use ferryx_terminal::{
    admission_store, foreground, metrics, output_hub, preferences, program_status,
    program_status_ingest, protocol_dto, pty, screen_mirror, scrollback_budget, scrollback_store,
    session, session_lifecycle, shell, spawn_env, suspension, PtyError,
};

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
mod foreground_tests;
#[cfg(test)]
mod program_status_ingest_tests;
#[cfg(test)]
mod remote_runtime_tests;
#[cfg(test)]
mod tests;
