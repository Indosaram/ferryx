//! The local terminal core: PTY sessions, output hub, screen mirror, retained history,
//! scrollback budget and foreground detection. The daemon's service layer, the paired and remote
//! adapters and the agent startup policy stay in the backend, which re-exports these paths.

mod error;

pub mod admission_store;
pub mod command_finish;
pub mod foreground;
pub mod metrics;
pub mod output_hub;
#[cfg(target_os = "linux")]
pub mod pane_reaper;
pub mod preferences;
pub mod program_status;
pub mod program_status_ingest;
pub mod protocol_dto;
pub mod pty;
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
pub mod qa_liveness;
pub mod rich_blocks;
pub use ferryx_terminal_types::remote_status_key;
pub mod screen_mirror;
pub mod scrollback_budget;
pub mod scrollback_store;
pub mod search_paths;
pub mod session;
pub mod session_lifecycle;
pub mod shell;
pub mod spawn_env;
pub mod suspension;
#[cfg(windows)]
pub use suspension::windows::install_ownership_verifier;

pub use error::{PtyError, RemoteFailure, RemoteFailureKind};
pub use output_hub::*;
pub use preferences::*;
pub use protocol_dto::*;
pub use pty::*;
pub use scrollback_budget::*;
pub use scrollback_store::*;
pub use session::*;
pub use session_lifecycle::*;
pub use shell::*;
pub use suspension::{
    classify_stop_source, resume_owned, stop_for_owned_suspension, ActuationReceipt, StopGuarantee,
    SuspensionError, SuspensionSource, SuspensionTarget,
};

#[cfg(test)]
mod scrollback_budget_tests;
#[cfg(test)]
mod tests;
