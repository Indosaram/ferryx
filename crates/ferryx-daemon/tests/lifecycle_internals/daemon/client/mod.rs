pub use ferryx_daemon::daemon::client::*;

use crate::daemon::owner_admission;
use crate::daemon::protocol::DaemonResponse;
use crate::daemon::protocol::{DaemonRequest, DAEMON_PROTOCOL_VERSION};
use crate::daemon::protocol::{
    TunnelForgetHostRequest, TunnelInvalidateHostRequest, TunnelSpecsSaveRequest,
    TunnelStartRequest, TunnelStopRequest,
};
use crate::remote::protocol::RemoteActiveDesktopSelection;
use crate::terminal::TerminalSignal;
use bytes::Bytes;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde_json::json;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader};
use tokio::sync::Mutex;

#[cfg(unix)]
mod client_handover_tests;
#[cfg(unix)]
mod control_upgrade_route_tests;
#[cfg(unix)]
mod tests;
#[cfg(windows)]
mod windows_tests;
