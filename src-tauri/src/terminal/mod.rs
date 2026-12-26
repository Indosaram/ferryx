//! The backend's terminal layer. The local core lives in `ferryx-terminal` and the runtime layer
//! lives in `ferryx-terminal-runtime`; this module connects `TerminalService` to the daemon's
//! keeper/legacy-route bridges, keeps the orphan-rule trait impls and QA liveness harness, and
//! re-exports the complete `terminal::*` surface.

pub(crate) mod daemon_bridge;
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
pub(crate) mod qa_liveness;
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
pub use qa_liveness::run_exact_pid_probe;
pub mod remote_status_key;
pub mod service;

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

impl output_hub::GridFrameSink for crate::remote::mirror::GridSubscriber {
    type Frame = crate::remote::protocol::RemoteGridFrame;

    fn scrollback(&self) -> usize {
        self.scrollback()
    }

    fn frame(&mut self, frame: screen_mirror::MirrorFrame) -> Self::Frame {
        self.frame(frame)
    }
}

impl pty::AgentIntegrationSetting for crate::daemon::agent_extension::AgentIntegration {
    fn enabled(&self) -> bool {
        self.enabled()
    }
}

#[cfg(test)]
mod screen_mirror_grid_tests;
