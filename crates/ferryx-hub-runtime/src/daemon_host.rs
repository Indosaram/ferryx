//! Narrow daemon-host seam so `ferryx-hub-runtime` stays decoupled from `src-tauri`'s
//! `DaemonServer` and `HandoverManager`.

use std::sync::Arc;

use ferryx_daemon_client::daemon::handover::{SupervisorLeaseHandover, SupervisorLeaseTransfer};
use ferryx_daemon_client::daemon::session_service::{PaneSpawnOptions, SpawnOptions};
use ferryx_paired_host_runtime::service::PairedHostService;
use ferryx_remote_gateway::remote::state::RemoteGatewayState;
use futures_util::future::BoxFuture;

/// Host capabilities the hub runtime needs from the owning daemon process.
pub trait HubDaemonHost: Send + Sync + 'static {
    fn remote_state(&self) -> &Arc<RemoteGatewayState>;

    fn paired_hosts(&self) -> &PairedHostService;

    fn set_supervisor_lease(&self, lease: Option<Arc<dyn SupervisorLeaseHandover>>);

    fn take_handed_supervisor_lease(&self) -> Option<SupervisorLeaseTransfer>;

    fn on_handover_commit(&self, cb: fn());

    fn spawn_pane_with_env<'a>(
        &'a self,
        client_request_id: &'a str,
        workspace_id: &'a str,
        options: (SpawnOptions, PaneSpawnOptions),
    ) -> BoxFuture<'a, Result<String, String>>;
}

/// Conversion into `Arc<dyn HubDaemonHost>` so `src-tauri` can pass `Arc<DaemonServer>`
/// directly to `hub_runtime::start` and switch helpers without explicit unsizing casts.
pub trait IntoHubDaemonHost {
    fn into_hub_daemon_host(self) -> Arc<dyn HubDaemonHost>;
}

impl<T: HubDaemonHost> IntoHubDaemonHost for Arc<T> {
    fn into_hub_daemon_host(self) -> Arc<dyn HubDaemonHost> {
        self
    }
}

impl IntoHubDaemonHost for Arc<dyn HubDaemonHost> {
    fn into_hub_daemon_host(self) -> Arc<dyn HubDaemonHost> {
        self
    }
}
