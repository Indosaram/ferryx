pub use ferryx_daemon::daemon::server::*;

pub use ferryx_foundation::runtime_paths::{
    ensure_runtime_directory, validate_safe_ownership_and_type, RuntimeNodeKind,
};

use super::handover::HandoverManager;
use super::session_service::*;
use crate::agent_detect::OwnerProof;
use crate::daemon::agent_state::{
    AgentState, AgentStateHub, AgentStateSubscription, IdentityCorrection,
};
use crate::daemon::protocol::DaemonSessionDetails;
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
use crate::worktree::WorktreeIdentity;
use background_tasks::*;
use bytes::Bytes;
use client_connections::*;
#[cfg(feature = "local-split-qa")]
pub(crate) use ferryx_foundation::runtime_paths::active_transport_qa_profile;
use foreground_observer::*;
#[cfg(unix)]
pub(crate) use handover_authority::*;
#[cfg(not(unix))]
use handover_authority::*;
use paired_sessions::*;
use parking_lot::{Mutex, RwLock};
use request_dispatch::*;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
pub(crate) use stream_pump::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
#[cfg(not(unix))]
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::UnixListener;
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::sync::broadcast;
use transferred_ownership::*;
pub(crate) use transport_endpoints::*;

pub mod control_server;
pub mod machine_gateway;
pub mod paired_fleet;
pub mod team_machine;

#[cfg(unix)]
mod a03_gateway_fixture;
#[cfg(unix)]
mod a04_shared_services_tests;
mod a05_compatibility_tests;
#[cfg(unix)]
mod agent_integration_tests;
mod agent_state_transport_tests;
mod endpoint_artifact_tests;
mod gateway_switch_tests;
#[cfg(unix)]
mod handover_accounting_tests;
mod identity_admission_tests;
#[cfg(unix)]
mod idle_cost_tests;
mod instance_lock_deadline_tests;
#[cfg(unix)]
mod live_inventory_paired_tests;
mod live_relay_apply_tests;
mod long_poll_ask_tests;
mod vault_barred_requests_tests;
#[cfg(feature = "hub")]
mod paired_fleet_standby_tests;
#[cfg(unix)]
mod paired_host_native_tests;
mod paired_inventory_capability_tests;
mod pane_liveness_adopted_ownership_tests;
mod pane_reader_rollback_tests;
mod prompt_changed_event_tests;
#[cfg(unix)]
mod protocol_release_tests;
#[cfg(feature = "local-split-qa")]
mod qa_write_ack_hold_close_tests;
#[cfg(unix)]
mod remote_ssh_tests;
mod ssh_grant_gateway_tests;
#[cfg(unix)]
mod ssh_survival_tests;
#[cfg(unix)]
mod tests;
#[cfg(unix)]
mod transfer_done_tests;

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

#[cfg(unix)]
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
