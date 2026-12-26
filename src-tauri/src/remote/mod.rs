pub use ferryx_remote_core::account_grants;
pub use ferryx_remote_core::account_protocol;
pub mod activity_lease;
pub mod api_catalog;
pub mod apns;
pub use ferryx_remote_core::approval_receipts;
pub use ferryx_remote_core::attach_client;
pub use ferryx_remote_core::attach_crypto;
pub use ferryx_foundation::attach_identity;
pub use ferryx_remote_gateway::remote::attach_router;
pub use ferryx_remote_core::auth;
pub mod backend;
pub use ferryx_browser_host::remote::{browser_admission, browser_backend, browser_ws};
pub use ferryx_remote_gateway::remote::browser_command_service;
pub use ferryx_browser::remote::browser_protocol;
pub use ferryx_remote_core::browser_security;
pub use ferryx_remote_gateway::remote::cloud_socket;
pub use ferryx_remote_core::companion_state;
pub use ferryx_remote_gateway::remote::dag_api;
pub use ferryx_remote_core::device_key;
pub use ferryx_remote_gateway::remote::device_logs;
pub mod direct_api;
pub use ferryx_remote_core::direct_lease;
pub mod discovery;
pub use ferryx_remote_gateway::remote::endpoint_hints;
pub use ferryx_remote_gateway::remote::exec_api;
pub use ferryx_remote_gateway::remote::filesystem;
pub mod headless_browser_backend;
pub use ferryx_remote_gateway::remote::host_guard;
pub use ferryx_remote_gateway::remote::input_ack;
pub use ferryx_remote_core::local_hostname;
pub use ferryx_daemon_client::remote::machine_agent_state;
pub mod machine_events;
pub mod machine_operation_journal;
pub mod machine_protocol;
pub use ferryx_remote_gateway::remote::mail_api;
pub mod mirror;
pub mod protocol;
pub mod push;
pub use ferryx_remote_gateway::remote::push_actor;
pub use ferryx_remote_core::push_seal;
pub mod reference_chat;
pub mod relay_client;
pub use ferryx_remote_core::relay_mux;
#[cfg(feature = "remote-desktop")]
pub use ferryx_remote_gateway::remote::remote_desktop;
pub mod repo_discovery;
pub mod resources_api;
pub use ferryx_remote_core::resume_pipe;
pub use ferryx_remote_core::sealed_offer;
pub use ferryx_remote_core::security_settings;
pub mod server;
pub use ferryx_remote_gateway::remote::session_api;
pub use ferryx_remote_core::session_transport;
pub use ferryx_remote_gateway::remote::ssh;
pub use ferryx_remote_gateway::remote::ssh_server;
pub mod state;
pub use ferryx_remote_core::sync_gate;
pub use ferryx_remote_gateway::remote::tcp_forward;
pub use ferryx_remote_core::tcp_keepalive;
pub use ferryx_remote_core::terminal_wire;
pub use ferryx_remote_gateway::remote::theme_api;
pub use ferryx_remote_gateway::remote::vault_sync_api;
pub use ferryx_remote_core::viewer_outbox;
pub mod webrtc_direct;
pub mod workspace_api;
pub use ferryx_remote_gateway::remote::workspace_catalog;
pub use ferryx_remote_gateway::remote::worktree_file_read;

/// Registers `src-tauri`'s mail and supervisor gateway bridges into `ferryx_remote_gateway`
/// once per process so gateway routers, middleware, and tests always see the live host services.
pub fn ensure_gateway_bridges_installed() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        #[cfg(feature = "mail")]
        ferryx_remote_gateway::mail_service::register_mail_gateway_service(std::sync::Arc::new(
            crate::daemon::mail_service::DaemonMailGatewayService,
        ));
        #[cfg(feature = "hub")]
        ferryx_remote_gateway::supervisor_bridge::register_supervisor_gateway_bridge(
            std::sync::Arc::new(crate::hub_runtime::HubSupervisorGatewayBridge),
        );
    });
}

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

#[cfg(test)]
mod exec_api_tests;

#[cfg(test)]
mod tcp_forward_tests;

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
