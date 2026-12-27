pub use ferryx_daemon::daemon::handover::*;

use crate::daemon::instance_lock::DaemonLockFiles;
use crate::daemon::manifest::{HandoverManifest, HandoverRoute};
use crate::terminal::TerminalService;
pub(crate) use ferryx_daemon_client::daemon::handover::COMMIT_DRAIN_DEADLINE;
pub(crate) use ferryx_daemon_client::daemon::handover::HANDOVER_BUSY;
use ferryx_foundation::runtime_paths::get_runtime_dir;
use parking_lot::{Mutex, RwLock};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, oneshot};

mod live_count_tests;
mod spawn_owner_tests;
#[cfg(unix)]
mod tests;
mod upgrade_action_tests;
