// allow: SIZE_OK — daemon IPC server implementation with routing, session persistence offloading, remote control, and streaming
#[path = "machine_gateway.rs"]
mod machine_gateway;
// Server side of the frozen control-v1 channel (todo 15).
#[path = "control_server.rs"]
mod control_server;
#[path = "paired_fleet.rs"]
pub(crate) mod paired_fleet;
#[cfg(any(unix, test))]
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
#[cfg(any(unix, test))]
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
    /// Local browser agent endpoint (`browser-daemon.sock` / `browser-daemon.port`) serving
    /// headless browser automation when no desktop app is attached.
    browser_agent_server: Arc<Mutex<Option<crate::ipc::browser_cli::BrowserCliServerHandle>>>,
    /// Daemon-owned browser tab/space/folder/profile registry (`<data>/browser/registry.sqlite`),
    /// guarded by `<data>/browser/registry.lock` across daemon handovers.
    pub(crate) browser_registry: Arc<crate::daemon::browser_registry::BrowserRegistryService>,
    /// Daemon-owned browser sync loop and `BrowserLibrary` (`browserSyncV1`), guarded by
    /// `<data>/browser/sync.lock`.
    pub(crate) browser_sync: Arc<crate::daemon::browser_sync::DaemonBrowserSyncService>,
}

#[cfg(test)]
mod agent_state_transport_tests;

#[cfg(all(test, unix))]
mod agent_integration_tests;

#[cfg(test)]
mod a05_compatibility_tests;

#[cfg(all(test, unix))]
#[path = "../paired_host/process_tests.rs"]
mod paired_host_process_tests;

#[cfg(all(test, unix))]
#[path = "../paired_host/native_operation_tests.rs"]
mod paired_host_operation_tests;

#[cfg(all(test, feature = "hub"))]
#[path = "paired_fleet_standby_tests.rs"]
mod paired_fleet_standby_tests;

#[cfg(test)]
mod paired_inventory_capability_tests;

#[cfg(all(test, unix))]
mod paired_host_native_tests;

#[cfg(all(test, unix))]
#[path = "a03_gateway_fixture.rs"]
mod a03_gateway_fixture;

/// Todo 11: live identity of a paired session across a client disconnect/reconnect (the
/// daemon-side equivalent of GUI quit/relaunch), and the uncertain-write fixture proving an
/// unacknowledged write is applied exactly once and never resent.
#[cfg(all(test, unix))]
mod live_inventory_paired_tests;

#[cfg(all(test, unix))]
#[path = "a04_shared_services_tests.rs"]
mod a04_shared_services_tests;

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
mod team_machine;

#[cfg(all(test, unix))]
mod transfer_done_tests;

#[cfg(test)]
mod long_poll_ask_tests;

#[cfg(all(test, unix))]
#[path = "ssh_survival_tests.rs"]
mod ssh_survival_tests;

#[cfg(all(test, unix))]
#[path = "handover_accounting_tests.rs"]
mod handover_accounting_tests;

#[cfg(all(test, unix, feature = "desktop"))]
#[path = "remote_ssh_tests.rs"]
mod remote_ssh_tests;

#[cfg(all(test, unix))]
mod protocol_release_tests;

#[cfg(all(test, unix))]
mod idle_cost_tests;

#[cfg(test)]
#[path = "gateway_switch_tests.rs"]
mod gateway_switch_tests;

#[cfg(test)]
mod live_relay_apply_tests;

#[cfg(all(test, unix))]
fn remote_spawn_relative_path(repo_root: &str, root: &str) -> String {
    let norm_repo = repo_root.replace('\\', "/");
    let norm_root = root.replace('\\', "/");

    let repo_parts: Vec<&str> = norm_repo.split('/').filter(|s| !s.is_empty()).collect();
    let root_parts: Vec<&str> = norm_root.split('/').filter(|s| !s.is_empty()).collect();

    if root_parts.len() < repo_parts.len() {
        return String::new();
    }

    let is_windows = (norm_repo.len() >= 2 && norm_repo.as_bytes()[1] == b':')
        || norm_repo.starts_with("//")
        || (norm_root.len() >= 2 && norm_root.as_bytes()[1] == b':')
        || norm_root.starts_with("//");

    for (repo_part, root_part) in repo_parts.iter().zip(root_parts.iter()) {
        if is_windows {
            if repo_part.to_lowercase() != root_part.to_lowercase() {
                return String::new();
            }
        } else if repo_part != root_part {
            return String::new();
        }
    }

    root_parts[repo_parts.len()..].join("/")
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(test)]
mod instance_lock_deadline_tests;

#[cfg(test)]
mod identity_admission_tests;

#[cfg(test)]
mod ssh_grant_gateway_tests;
