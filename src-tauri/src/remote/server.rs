//! Thin `src-tauri` adapter over `ferryx_remote_gateway::remote::server` that ensures mail and
//! supervisor bridges are installed before building routers or listeners, and mounts the
//! `src-tauri`-local `machine_owner_socket`, `supervisor_*_api`, `voice_api`, and gateway tests.

pub use ferryx_remote_gateway::remote::server::*;

#[path = "agent_control_service.rs"]
pub mod agent_control_service;
#[cfg(feature = "hub")]
#[path = "live_voice_api.rs"]
pub(crate) mod live_voice_api;
#[path = "machine_output_writer.rs"]
pub mod machine_output_writer;
#[path = "machine_owner_socket.rs"]
pub(crate) mod machine_owner_socket;
#[cfg(feature = "hub")]
#[path = "supervisor_api.rs"]
pub(crate) mod supervisor_api;
#[cfg(feature = "hub")]
#[path = "supervisor_chat_api.rs"]
pub(crate) mod supervisor_chat_api;
#[cfg(feature = "hub")]
#[path = "supervisor_chat_peer_api.rs"]
pub(crate) mod supervisor_chat_peer_api;
#[cfg(feature = "hub")]
#[path = "supervisor_memory_peer_api.rs"]
pub(crate) mod supervisor_memory_peer_api;
#[cfg(feature = "hub")]
#[path = "voice_api.rs"]
pub(crate) mod voice_api;

#[allow(unused_imports)]
use crate::remote::auth::{AuthError, DeviceAccessScope, DeviceInfo, DevicePermission};
#[allow(unused_imports)]
use crate::remote::backend::{
    RecoveryStream, RemoteRecoveryStatus, RemoteSessionBackend, RemoteSessionDetails,
};
#[allow(unused_imports)]
use crate::remote::browser_admission::AdmissionController;
#[allow(unused_imports)]
use crate::remote::browser_backend::{DesktopScope, RemoteBrowserBackend, RemoteBrowserError};
#[allow(unused_imports)]
use crate::remote::browser_protocol::ServerMessage;
#[allow(unused_imports)]
use crate::remote::browser_security::sanitize_public_string;
#[allow(unused_imports)]
use crate::remote::browser_ws::BrowserWsSession;
#[allow(unused_imports)]
use crate::remote::mirror::{GridSource, RemoteTerminalMirror, SharedGridMirror};
#[allow(unused_imports)]
use crate::remote::protocol::RemoteGridFrame;
#[allow(unused_imports)]
use crate::remote::protocol::{
    ClientControlMessage, RemoteActiveDesktopSelection, RemoteCreateWorktreeRequest,
    RemoteDeleteWorktreeRequest, RemoteEventMessage, RemoteProjectInfo,
    RemoteSelectWorkspaceRequest, RemoteSelectionRequestPayload, RemoteTerminalSession,
    RemoteTerminalTabInfo, RemoteWorkspaceState, RemoteWorktreeInfo,
};
#[allow(unused_imports)]
use crate::remote::reference_chat::control as reference_control;
#[allow(unused_imports)]
use crate::remote::reference_chat::files as reference_files;
#[allow(unused_imports)]
use crate::remote::reference_chat::history as reference_history;
#[allow(unused_imports)]
use crate::remote::reference_chat::input::{self as reference_input, ReferenceInputClock};
#[allow(unused_imports)]
use crate::remote::reference_chat::payload as reference_payload;
#[allow(unused_imports)]
use crate::remote::reference_chat::prompts as reference_prompts;
#[allow(unused_imports)]
use crate::remote::reference_chat::screen_cache as reference_screen_cache;
#[allow(unused_imports)]
use crate::remote::reference_chat::types as reference_types;
#[allow(unused_imports)]
use crate::remote::reference_chat::watch as reference_watch;
#[allow(unused_imports)]
use crate::remote::state::{
    RemoteGatewayState, RemoteNetworkMode, REMOTE_ACTIVE_SELECTION_CHANGED_EVENT,
};
#[allow(unused_imports)]
use crate::scoped_contracts::{
    AttachmentReceipt, ScopeError, ScopeErrorCode, ATTACHMENT_MAX_FILE_BYTES,
};
#[allow(unused_imports)]
use crate::terminal::{AttachmentSnapshot, OutputChunk, SessionAttachment, TerminalSignal};
#[allow(unused_imports)]
use crate::worktree::{parse_host_scoped_session_id, CreateWorktreeOptions, WorktreeIdentity};
#[allow(unused_imports)]
use axum::{
    extract::{
        rejection::QueryRejection,
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path as AxumPath, Query, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
#[allow(unused_imports)]
use futures_util::future::BoxFuture;
#[allow(unused_imports)]
use futures_util::{SinkExt, StreamExt};
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::net::SocketAddr;
#[allow(unused_imports)]
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::sync::Arc;
#[allow(unused_imports)]
use std::time::{Duration, Instant};
#[allow(unused_imports)]
use tokio::sync::broadcast;
#[allow(unused_imports)]
use tokio::sync::mpsc;
#[allow(unused_imports)]
use tower_http::cors::{AllowOrigin, Any, CorsLayer};

pub fn create_remote_router(state: Arc<RemoteGatewayState>) -> Router {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::create_remote_router(state)
}

pub async fn start_remote_server(
    state: Arc<RemoteGatewayState>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::start_remote_server(state).await
}

pub async fn start_remote_server_with_resolver(
    state: Arc<RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::start_remote_server_with_resolver(state, resolver).await
}

pub async fn start_remote_server_with_resolver_and_insecure_opt_in(
    state: Arc<RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
    allow_insecure_direct: bool,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::start_remote_server_with_resolver_and_insecure_opt_in(
        state,
        resolver,
        allow_insecure_direct,
    )
    .await
}

pub async fn start_loopback_only_remote_server(
    state: Arc<RemoteGatewayState>,
    port: u16,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::start_loopback_only_remote_server(state, port).await
}

pub async fn start_remote_server_strict_with_resolver(
    state: Arc<RemoteGatewayState>,
    resolver: Arc<dyn crate::remote::state::InterfaceResolver>,
) -> Result<(RemoteServerHandle, SocketAddr), String> {
    crate::remote::ensure_gateway_bridges_installed();
    ferryx_remote_gateway::remote::server::start_remote_server_strict_with_resolver(state, resolver)
        .await
}

#[cfg(test)]
mod attention_inventory_tests;

/// D1.13: a direct-path switch redials an open terminal from the same device while its relayed
/// socket may still hold the lease, so the occupancy check must hand the device its own lease
/// instead of answering `CONTROL_CONFLICT`.
#[cfg(test)]
mod same_device_reconnect_tests;

#[cfg(all(test, unix))]
#[path = "../../tests/support/machine_input_cancellation.rs"]
pub(crate) mod machine_input_cancellation_tests;
#[cfg(test)]
#[path = "../../tests/support/machine_input_fixture.rs"]
pub(crate) mod machine_input_fixture;

#[cfg(test)]
mod published_origin_tests;

#[cfg(test)]
mod gateway_capability_name_tests;

#[cfg(test)]
mod file_read_session_base_tests;

#[cfg(test)]
mod paired_browser_command_tests;

#[cfg(test)]
mod install_progress_tests;

#[cfg(test)]
mod reference_history_watch_route_tests;

#[cfg(test)]
mod acknowledge_outcome_status_tests;

#[cfg(test)]
#[path = "desktop_reference_chat_tests.rs"]
mod desktop_reference_chat_tests;

#[cfg(test)]
mod user_activity_tests;

#[cfg(test)]
mod reference_card_answer_status_tests;

#[cfg(test)]
#[path = "p19_insecure_direct_tests.rs"]
mod p19_insecure_direct_tests;

#[cfg(test)]
#[path = "p20_insecure_relay_tests.rs"]
mod p20_insecure_relay_tests;

#[cfg(test)]
#[path = "events_socket_lease_tests.rs"]
mod events_socket_lease_tests;

#[cfg(test)]
#[path = "token_lifetime_tests.rs"]
mod token_lifetime_tests;

#[cfg(test)]
#[path = "preference_http_tests.rs"]
mod preference_http_tests;

#[cfg(test)]
#[path = "cors_allowlist_tests.rs"]
mod cors_allowlist_tests;

#[cfg(test)]
#[path = "capability_tests.rs"]
mod capability_tests;

#[cfg(test)]
#[path = "reference_chat_query_tests.rs"]
mod reference_chat_query_tests;

#[cfg(test)]
mod vault_routes_tests;

#[cfg(test)]
mod tests;
