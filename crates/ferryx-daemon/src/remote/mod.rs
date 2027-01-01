//! Daemon-side remote session backend adapters, machine owner socket forwarder, and
//! gateway bridge registration (`DaemonMailGatewayService` + `HubSupervisorGatewayBridge`).

pub mod backend;
pub mod server;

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
    companion_state, design_mode, device_key, direct_lease, local_hostname, relay_mux, resume_pipe,
    sealed_offer, security_settings, session_transport, sync_gate, tcp_keepalive, terminal_wire,
    viewer_outbox,
};
pub use ferryx_remote_direct::discovery;
#[cfg(feature = "remote-desktop")]
pub use ferryx_remote_gateway::remote::remote_desktop;
pub use ferryx_remote_gateway::remote::{
    api_catalog, attach_router, browser_command_service, cloud_socket, dag_api, device_logs,
    direct_api, endpoint_hints, exec_api, filesystem, host_guard, input_ack, machine_events,
    machine_operation_journal, mail_api, push_actor, reference_chat, repo_discovery, resources_api,
    session_api, ssh, ssh_server, state, tcp_forward, theme_api, vault_approval_push,
    vault_sync_api, webrtc_direct, workspace_api, workspace_catalog, worktree_file_read,
    worktree_file_stream,
};
pub use ferryx_remote_push::{apns, push};
pub use ferryx_remote_relay_client as relay_client;

/// Registers the daemon's mail and supervisor gateway bridges into `ferryx_remote_gateway`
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
            std::sync::Arc::new(ferryx_hub_runtime::hub_runtime::HubSupervisorGatewayBridge),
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
