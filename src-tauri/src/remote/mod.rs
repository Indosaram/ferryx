pub use ferryx_remote_core::account_grants;
pub use ferryx_remote_core::account_protocol;
pub mod activity_lease;
pub mod api_catalog;
pub mod apns;
pub use ferryx_remote_core::approval_receipts;
pub use ferryx_remote_core::attach_client;
pub use ferryx_remote_core::attach_crypto;
pub use ferryx_foundation::attach_identity;
pub mod attach_router;
pub use ferryx_remote_core::auth;
pub mod backend;
pub use ferryx_browser_host::remote::{browser_admission, browser_backend, browser_ws};
pub mod browser_command_service;
pub use ferryx_browser::remote::browser_protocol;
pub use ferryx_remote_core::browser_security;
pub mod cloud_socket;
pub use ferryx_remote_core::companion_state;
pub mod dag_api;
pub use ferryx_remote_core::device_key;
pub mod device_logs;
pub mod direct_api;
pub use ferryx_remote_core::direct_lease;
pub mod discovery;
pub mod endpoint_hints;
pub mod exec_api;
pub(crate) mod filesystem;
pub mod headless_browser_backend;
pub mod host_guard;
pub mod input_ack;
pub use ferryx_remote_core::local_hostname;
pub use ferryx_daemon_client::remote::machine_agent_state;
pub mod machine_events;
pub mod machine_operation_journal;
pub mod machine_protocol;
pub mod mail_api;
pub mod mirror;
pub mod protocol;
pub mod push;
pub mod push_actor;
pub use ferryx_remote_core::push_seal;
pub mod reference_chat;
pub mod relay_client;
pub use ferryx_remote_core::relay_mux;
#[cfg(feature = "remote-desktop")]
pub mod remote_desktop;
pub(crate) mod repo_discovery;
pub(crate) mod resources_api;
pub use ferryx_remote_core::resume_pipe;
pub use ferryx_remote_core::sealed_offer;
pub use ferryx_remote_core::security_settings;
pub mod server;
pub(crate) mod session_api;
pub use ferryx_remote_core::session_transport;
mod ssh;
pub mod ssh_server;
pub mod state;
pub use ferryx_remote_core::sync_gate;
pub mod tcp_forward;
pub use ferryx_remote_core::tcp_keepalive;
pub use ferryx_remote_core::terminal_wire;
pub(crate) mod theme_api;
pub(crate) mod vault_sync_api;
pub use ferryx_remote_core::viewer_outbox;
pub mod webrtc_direct;
pub mod workspace_api;
pub mod workspace_catalog;
pub(crate) mod worktree_file_read;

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

#[cfg(all(test, unix))]
mod tests;

pub use ferryx_remote_core::design_mode;

#[cfg(test)]
mod filesystem_tests;
#[cfg(test)]
mod relay_e2e_unit_tests;
#[cfg(test)]
mod relay_mux_gateway_tests;

#[cfg(test)]
mod workspace_api_tests;

// The layout route binds a private loopback listener, so it runs on every target.
#[cfg(test)]
#[path = "layout_route_tests.rs"]
mod layout_route_tests;

// Calls the real /api/v1/workspace/state, so it runs on every target.
#[cfg(test)]
#[path = "session_attention_privacy_tests.rs"]
mod session_attention_privacy_tests;

#[cfg(all(test, unix))]
#[path = "dag_paired_tests.rs"]
mod dag_paired_tests;

// The agent-state fixture binds relays over TCP loopback and drives the paired
// transport the desktop uses, so it must run on every target, not only Unix:
// `cfg(all(test, unix))` here silently executed zero tests on Windows.
#[cfg(test)]
#[path = "machine_agent_state_tests.rs"]
mod machine_agent_state_tests;

#[cfg(test)]
#[path = "machine_grid_tests.rs"]
mod machine_grid_tests;

#[cfg(test)]
#[path = "holder_label_http_tests.rs"]
mod holder_label_http_tests;

#[cfg(test)]
#[path = "worktree_file_read_tests.rs"]
mod worktree_file_read_tests;

#[cfg(test)]
#[path = "machine_grant_admission_tests.rs"]
pub(crate) mod machine_grant_admission_tests;

// Portable counterpart to `dag_paired_tests` (which needs a Unix listener): the
// paired DAG stream is exercised through `MachineClient::attach_dag`.
#[cfg(test)]
#[path = "machine_dag_paired_tests.rs"]
mod machine_dag_paired_tests;

// The relay socket-forward stream: proves bytes round-trip to the host's RPC socket over an
// end-to-end encrypted relay session, and that the plaintext ticket path stays refused.
#[cfg(all(test, unix))]
#[path = "cloud_socket_forward_tests.rs"]
mod cloud_socket_forward_tests;

#[cfg(test)]
mod browser_backend_gateway_tests;

#[cfg(test)]
mod browser_protocol_tests;

#[cfg(test)]
mod browser_security_tests;

#[cfg(all(test, feature = "desktop"))]
mod browser_lifecycle_tests;

/// A test WebSocket handshake callback that only inspects the request and accepts it.
#[cfg(test)]
pub(crate) struct InspectHandshake<F>(pub F);

#[cfg(test)]
impl<F> tokio_tungstenite::tungstenite::handshake::server::Callback for InspectHandshake<F>
where
    F: FnOnce(&tokio_tungstenite::tungstenite::handshake::server::Request),
{
    fn on_request(
        self,
        request: &tokio_tungstenite::tungstenite::handshake::server::Request,
        response: tokio_tungstenite::tungstenite::handshake::server::Response,
    ) -> Result<
        tokio_tungstenite::tungstenite::handshake::server::Response,
        tokio_tungstenite::tungstenite::handshake::server::ErrorResponse,
    > {
        (self.0)(request);
        Ok(response)
    }
}
