//! Daemon terminal service wrapper, keeper/legacy-route bridge, pure paired startup helpers,
//! and QA liveness harness.

pub(crate) mod daemon_bridge;
pub mod paired_startup;
#[cfg(feature = "local-split-qa")]
pub mod qa_liveness;
#[cfg(feature = "local-split-qa")]
pub use qa_liveness::run_exact_pid_probe;
pub mod service;

pub use ferryx_terminal_runtime::{
    continue_startup, launch_startup, manual_ssh, paired_daemon, paired_runtime, remote, resume_cwd,
};
pub use ferryx_terminal_types::remote_status_key;

#[cfg(windows)]
pub use ferryx_terminal::install_ownership_verifier;
pub use ferryx_terminal::{
    admission_store, foreground, metrics, output_hub, preferences, program_status,
    program_status_ingest, protocol_dto, pty, screen_mirror, scrollback_budget,
    scrollback_store, session, shell, spawn_env, suspension, PtyError,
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

impl pty::AgentIntegrationSetting for crate::daemon::agent_extension::AgentIntegration {
    fn enabled(&self) -> bool {
        self.enabled()
    }
}
