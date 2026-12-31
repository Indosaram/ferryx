//! Headless HTTP/WebSocket remote gateway modules.

pub use ferryx_browser::remote::browser_protocol;
pub use ferryx_browser_host::remote::{
    browser_admission, browser_backend, browser_ws, headless_browser_backend,
};
pub use ferryx_daemon_client::remote::{machine_agent_state, machine_protocol};
pub use ferryx_foundation::attach_identity;
pub use ferryx_power::activity_lease;
pub use ferryx_reference_chat::{mirror, protocol};
pub use ferryx_remote_core::{
    account_grants, account_protocol, attach_client, attach_crypto, auth, browser_security,
    companion_state, design_mode, device_key, direct_lease, local_hostname, push_seal, relay_mux,
    resume_pipe, sealed_offer, security_settings, session_transport, sync_gate, tcp_keepalive,
    terminal_wire, viewer_outbox,
};
pub use ferryx_remote_direct::discovery;
pub use ferryx_remote_push::{apns, push};
pub use ferryx_remote_relay_client as relay_client;
pub use ferryx_terminal_runtime::remote_backend as backend;

pub mod api_catalog;
pub mod attach_router;
pub mod browser_agent_ws;
pub mod browser_command_service;
pub mod cloud_socket;
pub mod dag_api;
pub mod device_grants;
pub mod device_logs;
pub mod device_selection;
pub mod direct_api;
pub mod endpoint_hints;
pub mod exec_api;
pub mod exec_jobs;
pub mod filesystem;
pub mod host_guard;
pub mod input_ack;
pub mod input_fence;
pub mod machine_events;
pub mod machine_operation_journal;
pub(crate) mod machine_operation_store;
pub mod mail_api;
pub mod push_actor;
pub mod reference_chat;
pub mod remote_approval;
#[cfg(test)]
mod remote_approval_tests;
#[cfg(feature = "remote-desktop")]
pub mod remote_desktop;
pub mod repo_discovery;
pub mod resources_api;
pub mod server;
pub mod session_api;
pub mod shown_path;
pub mod ssh;
pub mod ssh_server;
pub mod state;
pub mod tcp_forward;
pub mod theme_api;
pub mod vault_approval_push;
pub mod vault_sync_api;
pub mod webrtc_direct;
pub mod workspace_api;
pub mod workspace_catalog;
pub mod worktree_file_read;
pub mod worktree_file_stream;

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
