pub use ferryx_daemon::terminal::qa_liveness::*;

use super::service::auto_resume_suspension;
use super::suspension::{classify_stop_source, resume_owned, SuspensionSource, SuspensionTarget};
use super::{PtySession, TerminalService};
use ferryx_foundation::qa_barrier::{self, write_json_atomic, QaBarrierChannel};
use ferryx_terminal::qa_liveness::owned_process_identity;
pub(crate) use ferryx_terminal::qa_liveness::OwnedProcessIdentity;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};

mod local_owner_audit_tests;
mod local_owner_command_tests;
mod tests;
