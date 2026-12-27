pub use ferryx_daemon::daemon::update_pending::*;

use crate::daemon::control::{
    self, ControlConnection, ControlReply, ControlRequest, CODE_COUNT_CHANGED,
};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

mod tests;
