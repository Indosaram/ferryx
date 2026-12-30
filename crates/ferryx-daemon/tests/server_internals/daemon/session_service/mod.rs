pub use ferryx_daemon::daemon::session_service::*;

use super::workspace_service::DaemonWorkspaceService;
use crate::daemon::agent_state::AgentStateHub;
use crate::daemon::protocol::{
    AgentProviderSessionKey, DaemonRemoteEvent, DaemonResponse, DaemonSessionDetails,
    TerminalStartup,
};
use crate::remote::machine_protocol::{drop_retired_shared_panes, SharedLayout, SharedTab};
use crate::session::{load_session_from_path, save_session_to_path};
use crate::terminal::{PtySessionState, TerminalService};
use crate::worktree::WorktreeIdentity;
use parking_lot::{Mutex, RwLock};
pub(crate) use session_metadata_provider::AgentReportObservation;
use std::time::{SystemTime, UNIX_EPOCH};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

pub mod session_metadata_events;
pub mod session_metadata_provider;

#[cfg(unix)]
mod launch_profile_tests;
mod layout_store_tests;
pub(crate) mod machine_tests;
mod pane_custody_tests;
#[cfg(unix)]
mod pane_tool_gate_tests;
mod remote_request_sweep_tests;
mod tests;
#[cfg(unix)]
mod vault_gate_tests;
