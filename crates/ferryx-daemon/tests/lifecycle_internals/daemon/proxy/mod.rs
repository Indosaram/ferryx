pub use ferryx_daemon::daemon::proxy::*;

use crate::daemon::agent_state::{
    wire_identity, AgentState, AgentStateHub, AgentStateSubscription,
};
use crate::daemon::client::read_transport_token;
use crate::daemon::manifest::{get_manifest_path, HandoverManifest};
use crate::daemon::protocol::{
    DaemonRequest, DaemonResponse, DaemonSessionDetails, DaemonStreamMessage,
    DAEMON_PROTOCOL_VERSION,
};
use crate::remote::backend::{OutcomeAckError, RemoteSessionBackend, RemoteSessionDetails};
use crate::terminal::{
    AttachmentSnapshot, OutputChunk, PtySessionState, SessionAttachment, TerminalService,
    TerminalSignal,
};
use futures_util::future::BoxFuture;
use parking_lot::RwLock;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
#[cfg(not(unix))]
use tokio::net::TcpStream as LegacyStream;
#[cfg(unix)]
use tokio::net::UnixStream as LegacyStream;
use tokio::sync::broadcast;

pub mod legacy_peer_liveness;

#[cfg(unix)]
mod attach_snapshot_tests;
#[cfg(unix)]
mod dead_peer_listing_tests;
#[cfg(unix)]
mod dead_predecessor_listing_tests;
#[cfg(unix)]
mod legacy_recovery_tests;
mod route_absence_tests;
mod ssh_projection_tests;
