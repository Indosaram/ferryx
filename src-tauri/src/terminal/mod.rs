//! The backend's terminal layer. The local core lives in `ferryx-terminal`; this module keeps the
//! service, the paired and remote adapters and the agent startup policy, and connects them to it.

use std::path::{Path, PathBuf};

pub(crate) mod continue_startup;
pub mod launch_startup;
pub mod manual_ssh;
pub mod paired_daemon;
pub mod paired_runtime;
pub mod protocol_dto;
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
pub(crate) mod qa_liveness;
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
pub use qa_liveness::run_exact_pid_probe;
pub mod remote;
#[cfg(test)]
mod remote_runtime_tests;
pub mod remote_status_key;
pub(crate) mod resume_cwd;
pub mod service;
pub mod shell;

#[cfg(windows)]
pub use ferryx_terminal::install_ownership_verifier;
pub use ferryx_terminal::{
    admission_store, output_hub, preferences, program_status, program_status_ingest, pty,
    screen_mirror, scrollback_budget, session, spawn_env, suspension, PtyError,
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

impl program_status_ingest::ProgramStatusPublisher for crate::daemon::agent_state::AgentStateHub {
    fn publish(&self, session_id: &str, change: &program_status_ingest::ProgramStatusChange) {
        self.publish_protocol(session_id, change.revision, change.summary.as_ref());
    }
}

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

impl pty::SpawnWorktrees for crate::worktree::manager::WorktreeManager {
    fn canonical_allowed_path(&self, path: &Path) -> Result<PathBuf, PtyError> {
        self.canonical_allowed_path(path)
            .map_err(|error| PtyError::Other(error.to_string()))
    }

    fn workspace_id(&self, canonical_worktree: &Path) -> Option<String> {
        self.find_worktree(canonical_worktree)
            .ok()
            .flatten()
            .and_then(|w| w.orca_info())
            .map(|info| info.ws_id)
    }
}

#[cfg(test)]
mod foreground_tests;
#[cfg(test)]
mod program_status_ingest_tests;
#[cfg(test)]
mod screen_mirror_grid_tests;
#[cfg(test)]
mod tests;
