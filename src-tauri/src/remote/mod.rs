pub use ferryx_remote_core::account_grants;
pub use ferryx_remote_core::account_protocol;
pub mod activity_lease;
pub mod api_catalog;
pub mod apns;
pub use ferryx_foundation::attach_identity;
pub use ferryx_remote_core::approval_receipts;
pub use ferryx_remote_core::attach_client;
pub use ferryx_remote_core::attach_crypto;
pub use ferryx_remote_core::auth;
pub use ferryx_remote_gateway::remote::attach_router;
pub mod backend;
pub use ferryx_browser::remote::browser_protocol;
pub use ferryx_browser_host::remote::{browser_admission, browser_backend, browser_ws};
pub use ferryx_remote_gateway::remote::browser_agent_ws;
#[cfg(all(test, feature = "desktop"))]
mod browser_agent_ws_tests;
pub use ferryx_remote_core::browser_security;
pub use ferryx_remote_core::companion_state;
pub use ferryx_remote_core::device_key;
pub use ferryx_remote_gateway::remote::browser_command_service;
pub use ferryx_remote_gateway::remote::cloud_socket;
pub use ferryx_remote_gateway::remote::dag_api;
pub use ferryx_remote_gateway::remote::device_logs;
pub mod direct_api;
pub use ferryx_remote_core::direct_lease;
pub mod discovery;
pub use ferryx_remote_gateway::remote::endpoint_hints;
pub use ferryx_remote_gateway::remote::exec_api;
pub use ferryx_remote_gateway::remote::filesystem;
pub mod headless_browser_backend;
pub use ferryx_daemon_client::remote::machine_agent_state;
pub use ferryx_remote_core::local_hostname;
pub use ferryx_remote_gateway::remote::host_guard;
pub use ferryx_remote_gateway::remote::input_ack;
pub mod machine_events;
pub mod machine_operation_journal;
pub mod machine_protocol;
pub use ferryx_remote_gateway::remote::mail_api;
pub mod mirror;
pub mod protocol;
pub mod push;
pub use ferryx_remote_core::push_seal;
pub use ferryx_remote_gateway::remote::push_actor;
pub mod reference_chat;
pub mod relay_client;
pub use ferryx_remote_core::relay_mux;
pub use ferryx_remote_gateway::remote::remote_approval;
#[cfg(feature = "remote-desktop")]
pub use ferryx_remote_gateway::remote::remote_desktop;
pub mod repo_discovery;
pub mod resources_api;
pub use ferryx_remote_core::resume_pipe;
pub use ferryx_remote_core::sealed_offer;
pub use ferryx_remote_core::security_settings;
pub mod server;
pub use ferryx_remote_core::session_transport;
pub use ferryx_remote_gateway::remote::session_api;
pub use ferryx_remote_gateway::remote::ssh;
pub use ferryx_remote_gateway::remote::ssh_server;
pub mod state;
pub use ferryx_remote_core::sync_gate;
pub use ferryx_remote_core::tcp_keepalive;
pub use ferryx_remote_core::terminal_wire;
pub use ferryx_remote_core::viewer_outbox;
pub use ferryx_remote_gateway::remote::tcp_forward;
pub use ferryx_remote_gateway::remote::theme_api;
pub use ferryx_remote_gateway::remote::vault_sync_api;
pub mod webrtc_direct;
pub mod workspace_api;
pub use ferryx_remote_gateway::remote::workspace_catalog;
pub use ferryx_remote_gateway::remote::worktree_file_read;

/// Registers the daemon's mail and supervisor gateway bridges into `ferryx_remote_gateway`
/// once per process so gateway routers, middleware, and tests always see the live host services.
pub use ferryx_daemon::remote::ensure_gateway_bridges_installed;

pub use auth::*;
pub use backend::*;
pub use browser_admission::{
    AdmissionController, AdmissionOutcome, DriverBroker, DriverLease, SubscriberQueue,
    MAX_CAPTURED_BROWSERS, MAX_GLOBAL_DRIVERS, MAX_VIEWERS_PER_BROWSER,
};
pub use browser_backend::{
    BoxFuture, BrowserCapabilities, BrowserCommandContext, BrowserCommandResult,
    BrowserRemoteState, DesktopScope, InProcessBrowserServiceBackend, InProcessTestBackend,
    LocalIpcBrowserBackend, RemoteBrowserBackend, RemoteBrowserError, RemoteBrowserSessionSummary,
    UnavailableBrowserBackend,
};
pub use browser_protocol::{
    BinaryFrameHeader, BrowserCaptureRect, BrowserFrameMetadata, BrowserImageFormat,
    BrowserSubscribeOptions, ClientMessage, DecodedBrowserFrame, ProtocolCodecError, ServerMessage,
};
pub use browser_security::{require_permission, sanitize_url, RequestDeduplicator, SecurityError};
pub use browser_ws::{BrowserWsSession, WsConnectionState};
pub use mirror::*;
pub use protocol::*;
pub use server::*;
pub use state::*;

pub use ferryx_remote_core::design_mode;

#[cfg(all(test, unix))]
mod desktop_ipc_tests;

#[cfg(test)]
mod browser_backend_gateway_tests;

#[cfg(all(test, feature = "desktop"))]
mod browser_lifecycle_tests;
