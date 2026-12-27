// allow: SIZE_OK — daemon IPC server implementation with routing, session persistence offloading, remote control, and streaming
#[path = "machine_gateway.rs"]
pub mod machine_gateway;
// Server side of the frozen control-v1 channel (todo 15).
#[path = "control_server.rs"]
pub mod control_server;
#[path = "paired_fleet.rs"]
pub mod paired_fleet;
use super::handover::HandoverManager;
use super::session_service::*;
use crate::agent_detect::OwnerProof;
use crate::daemon::agent_state::{
    AgentState, AgentStateHub, AgentStateSubscription, IdentityCorrection,
};
#[cfg(any(unix, feature = "test-support"))]
use crate::daemon::protocol::DaemonSessionDetails;
#[cfg(feature = "test-support")]
use crate::daemon::protocol::TerminalStartup;
use crate::daemon::protocol::{uses_omo_store, AgentProviderSessionKey};
use crate::daemon::protocol::{
    AgentProviderSession, AgentStateReport, AgentStateReportLine, DaemonRemoteEvent,
    DaemonRemoteStatus, DaemonRequest, DaemonResponse, DaemonStreamMessage, HistorySegmentWire,
    CLOSE_WORKSPACE_SESSIONS_FAILED, DAEMON_PROTOCOL_VERSION,
};
use crate::remote::server::{
    start_loopback_only_remote_server, start_remote_server, RemoteServerHandle,
};
use crate::remote::state::{
    RemoteGatewayConfig, RemoteGatewayState, RemoteNetworkMode, REMOTE_GATEWAY_PORT,
};
use crate::session::{clear_session_from_path, load_session_from_path, save_session_to_path};
use crate::terminal::{PtyManager, TerminalOutputHub, TerminalService};
use crate::worktree::WorkspaceRegistry;
use bytes::Bytes;
use parking_lot::{Mutex, RwLock};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
#[cfg(not(unix))]
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::sync::broadcast;

#[cfg(feature = "local-split-qa")]
pub(crate) use ferryx_foundation::runtime_paths::active_transport_qa_profile;
#[cfg(unix)]
pub use ferryx_foundation::runtime_paths::clear_cloexec;
pub use ferryx_foundation::runtime_paths::{
    agent_state_socket_path, get_agent_state_socket_path, get_default_session_path,
    get_file_mtime_ms, get_legacy_runtime_dir, get_legacy_socket_path, get_lock_path,
    get_runtime_dir, get_socket_path, resolve_binary_identity, resolve_binary_identity_with,
    resolve_upgrade_target_exe, resolve_upgrade_target_exe_with,
};
pub use ferryx_foundation::runtime_paths::{
    dirs_next, get_persistent_lock_path, is_dev_runtime, resolve_session_path,
    session_dir_override, QA_GATEWAY_PORT_ENV,
};

pub mod agent_ingress;
pub mod background_tasks;
pub mod binary_upgrade;
pub mod capabilities;
pub mod client_connections;
pub mod construction;
pub mod foreground_observer;
pub mod handover_authority;
pub mod paired_sessions;
pub mod panel_events;
pub mod remote_gateway;
pub mod request_dispatch;
pub mod serve_loop;
pub mod ssh_store;
pub mod stream_pump;
pub mod subscription_streams;
pub mod transferred_ownership;
pub mod transport_endpoints;

pub use super::instance_lock::*;
pub use super::runtime_fs::*;
pub use agent_ingress::*;
use background_tasks::*;
#[cfg(unix)]
pub use binary_upgrade::*;
pub use capabilities::*;
use client_connections::*;
use foreground_observer::*;
#[cfg(unix)]
pub(crate) use handover_authority::*;
#[cfg(not(unix))]
use handover_authority::*;
use paired_sessions::*;
pub use panel_events::*;
pub use remote_gateway::*;
use request_dispatch::*;
pub use ssh_store::*;
pub(crate) use stream_pump::*;
#[cfg(any(unix, feature = "test-support"))]
use transferred_ownership::*;
pub(crate) use transport_endpoints::*;

pub use super::session_service::normalize_process_cwd;
pub use ferryx_foundation::runtime_paths::daemon_ssh_store_path;

pub struct DaemonServer {
    pub paired_hosts: crate::paired_host::service::PairedHostService,
    /// This daemon's watcher over its paired hosts' agent sessions, set at boot.
    pub paired_fleet:
        std::sync::OnceLock<Arc<crate::paired_host::fleet_watcher::PairedFleetWatcher>>,
    /// Connections subscribed to remote events, which carry paired-host inventory and
    /// reachability; the paired-host probe runs at its watched cadence while this is non-zero.
    pub paired_inventory_watchers: Arc<std::sync::atomic::AtomicUsize>,
    pub session_router: Arc<crate::daemon::proxy::SessionRouter>,
    pub handover_manager: Arc<crate::daemon::handover::HandoverManager>,
    resource_sampler: Arc<crate::daemon::resource_usage::ResourceSampler>,
    stream_attachments: StreamAttachmentRegistry,
    pub terminal_service: Arc<TerminalService>,
    pub workspace_registry: WorkspaceRegistry,
    pub remote_state: Arc<RemoteGatewayState>,
    pub remote_server_handle: Arc<Mutex<Option<RemoteServerHandle>>>,
    pub remote_configure_lock: tokio::sync::Mutex<()>,
    pub epoch: u64,
    binary_path: Option<String>,
    binary_mtime_ms: Option<u64>,
    pub session_service: Arc<DaemonSessionService>,
    /// Daemon-owned tunnel runtime, definitions writer and host observer. On
    /// Windows every dispatch arm refuses before touching it, so its runtime
    /// half is compiled out rather than stubbed.
    pub tunnel_dispatch: Arc<crate::daemon::tunnel_dispatch::TunnelDispatch>,
    /// Loopback TCP endpoint (`port`, bearer `token`) of the agent-state ingress, recorded once
    /// that ingress published its rendezvous record. `None` on unix, whose ingress is the socket
    /// path [`agent_state_socket_path`] returns, and `None` on every platform until then: every
    /// failure to bind or publish leaves it `None`, so it is `Some` only while a pane can discover
    /// the pair from disk.
    agent_state_endpoint: Mutex<Option<(u16, String)>>,
    /// Set once this boot's agent-state ingress was observed to fail. It is the only thing that
    /// separates "not published because binding or publishing FAILED" from "not published yet":
    /// the endpoint above is `None` in both cases, so a caller reporting an absent endpoint needs
    /// this flag to know whether it is looking at a degradation.
    agent_state_ingress_unavailable: std::sync::atomic::AtomicBool,
    /// Whether panes get the agent-state endpoint and boot installs the extension. Shared with
    /// the PTY manager, so a change applies to the next pane without a restart.
    pub agent_integration: Arc<crate::daemon::agent_extension::AgentIntegration>,
    /// Bearer token every connection must present before a request is dispatched. Windows has no
    /// filesystem ownership boundary on the transport, so the published port alone cannot
    /// authenticate a client.
    #[cfg(not(unix))]
    pub transport_token: String,
    /// Public endpoint files this daemon published or serves, removed on a clean exit while it
    /// is still the owner (shutdown_gracefully).
    published_endpoints: Mutex<Vec<EndpointArtifact>>,
    pub remote_event_tx: broadcast::Sender<DaemonRemoteEvent>,
    #[cfg(feature = "test-support")]
    _catalog_fixture: Option<tempfile::TempDir>,
    /// Test-only park point for a Close handler: after its response is flushed and before its
    /// RetirementGuard drops, the handler notifies .0 ("parked") and waits on .1 ("release").
    #[cfg(feature = "test-support")]
    close_park: std::sync::OnceLock<Arc<(tokio::sync::Notify, tokio::sync::Notify)>>,
    /// Test-only pane child pids counted alongside the live sessions' (`supervisor_peer`).
    #[cfg(feature = "test-support")]
    pub test_pane_pids: Mutex<std::collections::HashSet<u32>>,
    /// Which foreground process group reported each session's transient OSC 7501 records.
    protocol_reporters: Arc<crate::terminal::foreground::ProtocolReporters>,
    /// In-process keyferryx broker. The daemon owns its writer lock for its whole lifetime, and
    /// releases it at handover so exactly one generation ever writes the vault.
    pub vault: Arc<crate::vault::VaultBrokerSlot>,
    /// Local browser agent endpoint (`browser-daemon.sock` / `browser-daemon.port`) serving
    /// headless browser automation when no desktop app is attached.
    browser_agent_server:
        Arc<Mutex<Option<ferryx_browser_host::browser_cli::BrowserCliServerHandle>>>,
    /// Daemon-owned browser tab/space/folder/profile registry (`<data>/browser/registry.sqlite`),
    /// guarded by `<data>/browser/registry.lock` across daemon handovers.
    pub browser_registry: Arc<crate::daemon::browser_registry::BrowserRegistryService>,
    /// Daemon-owned browser sync loop and `BrowserLibrary` (`browserSyncV1`), guarded by
    /// `<data>/browser/sync.lock`.
    pub browser_sync: Arc<crate::daemon::browser_sync::DaemonBrowserSyncService>,
}

impl std::ops::Deref for DaemonServer {
    type Target = DaemonSessionService;
    fn deref(&self) -> &Self::Target {
        &self.session_service
    }
}

impl Default for DaemonServer {
    fn default() -> Self {
        Self::new()
    }
}

/// The daemon arms of the team-machine requests. Each routes to the service that owns its
/// state; none keeps state of its own.
pub mod team_machine;
