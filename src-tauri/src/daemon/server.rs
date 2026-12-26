// allow: SIZE_OK — daemon IPC server implementation with routing, session persistence offloading, remote control, and streaming
#[path = "machine_gateway.rs"]
mod machine_gateway;
// Server side of the frozen control-v1 channel (todo 15).
#[path = "control_server.rs"]
mod control_server;
#[path = "paired_fleet.rs"]
pub(crate) mod paired_fleet;
use super::handover::HandoverManager;
use super::session_service::*;
use crate::agent_detect::OwnerProof;
use crate::daemon::agent_state::{
    AgentState, AgentStateHub, AgentStateSubscription, IdentityCorrection,
};
#[cfg(any(unix, test))]
use crate::daemon::protocol::DaemonSessionDetails;
#[cfg(test)]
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
#[cfg(test)]
use crate::worktree::WorktreeIdentity;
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
#[cfg(all(test, unix))]
use tokio::net::UnixStream;
use tokio::sync::broadcast;

#[cfg(test)]
mod prompt_changed_event_tests;

#[cfg(test)]
mod pane_reader_rollback_tests;

#[cfg(test)]
mod pane_liveness_adopted_ownership_tests;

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
pub(crate) use ferryx_foundation::runtime_paths::{
    dirs_next, get_persistent_lock_path, is_dev_runtime, resolve_session_path,
    session_dir_override, QA_GATEWAY_PORT_ENV,
};

mod agent_ingress;
mod background_tasks;
mod binary_upgrade;
mod capabilities;
mod client_connections;
mod construction;
mod foreground_observer;
mod handover_authority;
mod paired_sessions;
mod panel_events;
mod remote_gateway;
mod request_dispatch;
mod serve_loop;
mod ssh_store;
mod stream_pump;
mod subscription_streams;
mod transferred_ownership;
mod transport_endpoints;

pub(crate) use super::instance_lock::*;
pub use super::runtime_fs::*;
pub use agent_ingress::*;
use background_tasks::*;
#[cfg(unix)]
pub use binary_upgrade::*;
pub(crate) use capabilities::*;
use client_connections::*;
use foreground_observer::*;
#[cfg(unix)]
pub(crate) use handover_authority::*;
#[cfg(not(unix))]
use handover_authority::*;
use paired_sessions::*;
pub(crate) use panel_events::*;
pub(crate) use remote_gateway::*;
use request_dispatch::*;
pub use ssh_store::*;
pub(crate) use stream_pump::*;
#[cfg(any(unix, test))]
use transferred_ownership::*;
pub(crate) use transport_endpoints::*;

#[cfg(test)]
#[test]
fn qa_gateway_port_is_qa_only_and_never_falls_back_silently() {
    assert_eq!(qa_gateway_port(Some("run"), None), Ok(None));
    assert_eq!(
        qa_gateway_port(None, Some("47000")),
        Ok(None),
        "no QA marker, no override"
    );
    if cfg!(feature = "local-split-qa") {
        assert_eq!(
            qa_gateway_port(Some("run"), Some(" 47000 ")),
            Ok(Some(47000))
        );
        assert!(qa_gateway_port(Some("run"), Some("80")).is_err());
        assert!(qa_gateway_port(Some("run"), Some("nope")).is_err());
    } else {
        assert_eq!(
            qa_gateway_port(Some("run"), Some("47000")),
            Ok(None),
            "a release build ignores it"
        );
    }
}

#[cfg(all(test, feature = "local-split-qa", feature = "native-terminal"))]
mod qa_write_ack_hold_close_tests;

#[cfg(test)]
mod endpoint_artifact_tests;

pub(crate) use super::session_service::normalize_process_cwd;

pub struct DaemonServer {
    paired_hosts: crate::paired_host::service::PairedHostService,
    /// This daemon's watcher over its paired hosts' agent sessions, set at boot.
    paired_fleet: std::sync::OnceLock<Arc<crate::paired_host::fleet_watcher::PairedFleetWatcher>>,
    /// Connections subscribed to remote events, which carry paired-host inventory and
    /// reachability; the paired-host probe runs at its watched cadence while this is non-zero.
    paired_inventory_watchers: Arc<std::sync::atomic::AtomicUsize>,
    pub session_router: Arc<crate::daemon::proxy::SessionRouter>,
    pub handover_manager: Arc<crate::daemon::handover::HandoverManager>,
    resource_sampler: Arc<crate::daemon::resource_usage::ResourceSampler>,
    stream_attachments: StreamAttachmentRegistry,
    terminal_service: Arc<TerminalService>,
    workspace_registry: WorkspaceRegistry,
    remote_state: Arc<RemoteGatewayState>,
    remote_server_handle: Arc<Mutex<Option<RemoteServerHandle>>>,
    remote_configure_lock: tokio::sync::Mutex<()>,
    epoch: u64,
    binary_path: Option<String>,
    binary_mtime_ms: Option<u64>,
    pub(crate) session_service: Arc<DaemonSessionService>,
    /// Daemon-owned tunnel runtime, definitions writer and host observer. On
    /// Windows every dispatch arm refuses before touching it, so its runtime
    /// half is compiled out rather than stubbed.
    pub(crate) tunnel_dispatch: Arc<crate::daemon::tunnel_dispatch::TunnelDispatch>,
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
    agent_integration: Arc<crate::daemon::agent_extension::AgentIntegration>,
    /// Bearer token every connection must present before a request is dispatched. Windows has no
    /// filesystem ownership boundary on the transport, so the published port alone cannot
    /// authenticate a client.
    #[cfg(not(unix))]
    transport_token: String,
    /// Public endpoint files this daemon published or serves, removed on a clean exit while it
    /// is still the owner (shutdown_gracefully).
    published_endpoints: Mutex<Vec<EndpointArtifact>>,
    remote_event_tx: broadcast::Sender<DaemonRemoteEvent>,
    #[cfg(test)]
    _catalog_fixture: Option<tempfile::TempDir>,
    /// Test-only park point for a Close handler: after its response is flushed and before its
    /// RetirementGuard drops, the handler notifies .0 ("parked") and waits on .1 ("release").
    #[cfg(test)]
    close_park: std::sync::OnceLock<Arc<(tokio::sync::Notify, tokio::sync::Notify)>>,
    /// Test-only pane child pids counted alongside the live sessions' (`supervisor_peer`).
    #[cfg(test)]
    pub(crate) test_pane_pids: Mutex<std::collections::HashSet<u32>>,
    /// Which foreground process group reported each session's transient OSC 7501 records.
    protocol_reporters: Arc<crate::terminal::foreground::ProtocolReporters>,
    /// In-process keyferryx broker. The daemon owns its writer lock for its whole lifetime, and
    /// releases it at handover so exactly one generation ever writes the vault.
    pub(crate) vault: Arc<crate::vault::VaultBrokerSlot>,
}

#[cfg(test)]
mod agent_state_transport_tests;

#[cfg(all(test, unix))]
#[allow(unused_imports)]
use {
    std::fs,
    std::path::{Path, PathBuf},
    std::sync::Arc,
    std::time::Duration,
    tokio::net::{UnixListener, UnixStream},
};

#[cfg(all(test, unix))]
#[path = "../paired_host/process_tests.rs"]
mod paired_host_process_tests;

#[cfg(all(test, unix))]
#[path = "../paired_host/native_operation_tests.rs"]
mod paired_host_operation_tests;
