//! Gateway integration tests for `remote::browser_backend` that construct `RemoteGatewayState`
//! and `RemoteGatewayManager` (kept in `ferryx` because `ferryx-browser-host` does not depend on
//! the terminal or gateway state).

use std::sync::Arc;

use crate::browser::manager::BrowserManager;
use crate::browser::remote_service::BrowserRemoteService;
use crate::remote::browser_backend::{
    InProcessBrowserServiceBackend, InProcessTestBackend, RemoteBrowserBackend,
};

#[tokio::test]
async fn test_r4_1_state_defaults_to_local_ipc_and_snapshot_source_injection() {
    // 1. RemoteGatewayState initializes with LocalIpcBrowserBackend
    let terminal = Arc::new(crate::terminal::TerminalService::default());
    let registry = crate::worktree::WorkspaceRegistry::new();
    let state = crate::remote::state::RemoteGatewayState::new(terminal, registry);
    let caps = state.browser_backend().capabilities().await;
    assert!(caps.supported_commands.contains(&"navigate".to_string()));
    assert!(caps.supported_commands.contains(&"click".to_string()));

    // 2. BrowserRemoteService accepts injected snapshot source
    let manager = Arc::new(BrowserManager::new());
    let broker = Arc::new(crate::browser::remote_driver::RemoteDriverBroker::new());
    let service = Arc::new(BrowserRemoteService::new((*manager).clone(), broker));

    let fake_source = Arc::new(
        crate::browser::snapshot_source::FakeBrowserSnapshotSource::new(
            crate::browser::snapshot_source::FakeSnapshotBehavior::Auto {
                width: 800,
                height: 600,
            },
        ),
    );
    service.set_snapshot_source(fake_source);

    // 3. InProcessBrowserServiceBackend routes with the injected source
    let backend = Arc::new(InProcessBrowserServiceBackend::new(
        Arc::clone(&service),
        Arc::clone(&manager),
    ));
    state.set_browser_backend(Arc::clone(&backend) as Arc<dyn RemoteBrowserBackend>);
    let updated_caps = state.browser_backend().capabilities().await;
    assert!(updated_caps.browser_available);
}

#[tokio::test]
async fn test_r5_1_remote_gateway_manager_from_daemon_retains_backend() {
    let client = Arc::new(crate::daemon::client::DaemonClient::new());
    let mgr = crate::ipc::remote::RemoteGatewayManager::from_daemon(client);
    assert!(mgr.browser_backend().is_none());

    let test_backend = Arc::new(InProcessTestBackend::new());
    mgr.set_browser_backend(test_backend.clone());
    assert!(
        mgr.browser_backend().is_some(),
        "RemoteGatewayManager::from_daemon must retain backend set via set_browser_backend"
    );
}
