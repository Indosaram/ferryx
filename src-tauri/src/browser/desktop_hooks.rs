//! Registers desktop app-shell callbacks into `ferryx-browser-desktop`.
//!
//! Bridges `DesktopNotificationActor`, `window_registry`, `RemoteGatewayState` /
//! `RemoteGatewayManager` reclaim, and `system_file_drop::file_drop_script` without creating
//! crate cycles between `ferryx` and `ferryx-browser-desktop`.

use std::any::Any;
use std::path::Path;
use std::sync::{Arc, Once};

#[cfg(any(unix, windows))]
use ferryx_browser_desktop::hooks::BoxFuture;
use ferryx_browser_desktop::hooks::{BrowserApprovalAlert, DesktopHooks, GatewayReclaimOutcome};

fn sync_approvals_for<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    alerts: &[BrowserApprovalAlert],
) {
    if let Some(actor) =
        tauri::Manager::try_state::<crate::notification::DesktopNotificationActor>(app)
    {
        use crate::notification::actor::BrowserApprovalAlert as ActorAlert;
        use crate::notification::{sanitize_text, truncate_text, MAX_BODY_LEN, MAX_TITLE_LEN};

        let sanitized: Vec<ActorAlert> = alerts
            .iter()
            .map(|alert| ActorAlert {
                id: alert.id.clone(),
                title: truncate_text(&sanitize_text(&alert.title), MAX_TITLE_LEN),
                body: truncate_text(&sanitize_text(&alert.body), MAX_BODY_LEN),
            })
            .collect();
        actor.sync_browser_approvals(&sanitized);
    }
}

fn submit_page_notification_for<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    origin: String,
    title: String,
    body: String,
) {
    if let Some(actor) =
        tauri::Manager::try_state::<crate::notification::DesktopNotificationActor>(app)
    {
        actor.submit_browser_page(origin, None, title, body);
    } else {
        tracing::debug!("page notification dropped: DesktopNotificationActor unavailable");
    }
}

fn reclaim_remote_gateway_for<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Option<GatewayReclaimOutcome> {
    if let Some(state) =
        tauri::Manager::try_state::<Arc<crate::remote::state::RemoteGatewayState>>(app)
    {
        let leases = state.admission_controller.reclaim_desktop_all();
        let sharing = state.admission_controller.sharing_registry().current();
        return Some(GatewayReclaimOutcome {
            lease_epoch: leases.iter().map(|l| l.lease_epoch).max().unwrap_or(1),
            sharing_state: Some(
                crate::browser::remote_bridge_protocol::BrowserSharingState::from(&sharing),
            ),
        });
    }
    if let Some(mgr) =
        tauri::Manager::try_state::<Arc<crate::ipc::remote::RemoteGatewayManager>>(app)
    {
        if let Some(state) = mgr.state() {
            let leases = state.admission_controller.reclaim_desktop_all();
            let sharing = state.admission_controller.sharing_registry().current();
            return Some(GatewayReclaimOutcome {
                lease_epoch: leases.iter().map(|l| l.lease_epoch).max().unwrap_or(1),
                sharing_state: Some(
                    crate::browser::remote_bridge_protocol::BrowserSharingState::from(&sharing),
                ),
            });
        }
    }
    None
}

fn remote_gateway_browser_service_epoch_for<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Option<u64> {
    let mgr = tauri::Manager::try_state::<Arc<crate::ipc::remote::RemoteGatewayManager>>(app)?;
    let state = mgr.state()?;
    Some(
        state
            .browser_service_epoch
            .load(std::sync::atomic::Ordering::Relaxed),
    )
}

struct FerryxDesktopHooks;

impl DesktopHooks for FerryxDesktopHooks {
    fn sync_browser_approvals(&self, app_any: &dyn Any, alerts: &[BrowserApprovalAlert]) {
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::Wry>>() {
            sync_approvals_for(app, alerts);
            return;
        }
        #[cfg(test)]
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::test::MockRuntime>>() {
            sync_approvals_for(app, alerts);
        }
    }

    fn submit_browser_page_notification(
        &self,
        app_any: &dyn Any,
        origin: String,
        title: String,
        body: String,
    ) {
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::Wry>>() {
            submit_page_notification_for(app, origin, title, body);
            return;
        }
        #[cfg(test)]
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::test::MockRuntime>>() {
            submit_page_notification_for(app, origin, title, body);
        }
    }

    fn focused_window_label(&self, app_any: &dyn Any) -> Option<String> {
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::Wry>>() {
            return crate::window_registry::focused_window(app)
                .map(|window| window.label().to_string());
        }
        #[cfg(test)]
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::test::MockRuntime>>() {
            return crate::window_registry::focused_window(app)
                .map(|window| window.label().to_string());
        }
        None
    }

    fn window_for_session_label(&self, app_any: &dyn Any, session_id: &str) -> Option<String> {
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::Wry>>() {
            return crate::window_registry::window_for_session(app, session_id)
                .map(|window| window.label().to_string());
        }
        #[cfg(test)]
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::test::MockRuntime>>() {
            return crate::window_registry::window_for_session(app, session_id)
                .map(|window| window.label().to_string());
        }
        None
    }

    fn record_window_owner(&self, app_any: &dyn Any, session_id: &str, window_label: &str) {
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::Wry>>() {
            crate::window_registry::record_owner(app, session_id, window_label);
            return;
        }
        #[cfg(test)]
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::test::MockRuntime>>() {
            crate::window_registry::record_owner(app, session_id, window_label);
        }
    }

    fn release_window_owner(&self, app_any: &dyn Any, session_id: &str) {
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::Wry>>() {
            crate::window_registry::release_owner(app, session_id);
            return;
        }
        #[cfg(test)]
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::test::MockRuntime>>() {
            crate::window_registry::release_owner(app, session_id);
        }
    }

    fn reclaim_remote_gateway(&self, app_any: &dyn Any) -> Option<GatewayReclaimOutcome> {
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::Wry>>() {
            return reclaim_remote_gateway_for(app);
        }
        #[cfg(test)]
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::test::MockRuntime>>() {
            return reclaim_remote_gateway_for(app);
        }
        None
    }

    fn file_drop_script(&self, paths: &[String], point: (f64, f64)) -> String {
        crate::system_file_drop::file_drop_script(paths, point)
    }

    fn remote_gateway_browser_service_epoch(&self, app_any: &dyn Any) -> Option<u64> {
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::Wry>>() {
            return remote_gateway_browser_service_epoch_for(app);
        }
        #[cfg(test)]
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::test::MockRuntime>>() {
            return remote_gateway_browser_service_epoch_for(app);
        }
        None
    }

    fn claim_browser_cli_endpoint(
        &self,
        endpoint_path: &Path,
    ) -> Result<Option<Box<dyn Any + Send>>, crate::browser::BrowserError> {
        ferryx_daemon::daemon::browser_cli_endpoint::claim_browser_cli_endpoint(endpoint_path)
    }

    #[cfg(unix)]
    fn daemon_peer_verified_unix<'a>(
        &'a self,
        stream: &'a tokio::net::UnixStream,
    ) -> BoxFuture<'a, bool> {
        Box::pin(ferryx_daemon::daemon::browser_cli_endpoint::daemon_peer_verified_unix(stream))
    }

    #[cfg(windows)]
    fn daemon_peer_verified_windows<'a>(
        &'a self,
        stream: &'a tokio::net::TcpStream,
    ) -> BoxFuture<'a, bool> {
        Box::pin(ferryx_daemon::daemon::browser_cli_endpoint::daemon_peer_verified_windows(stream))
    }

    fn daemon_client(
        &self,
        app_any: &dyn Any,
    ) -> Option<
        Arc<
            ferryx_daemon_client::daemon::client::DaemonClient<
                ferryx_daemon_client::daemon::client::RegisteredLifecycle,
            >,
        >,
    > {
        use ferryx_daemon_client::daemon::client::RegisteredLifecycle;
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::Wry>>() {
            return tauri::Manager::try_state::<Arc<crate::daemon::DaemonClient>>(app)
                .map(|state| Arc::new(state.inner().with_lifecycle::<RegisteredLifecycle>()));
        }
        #[cfg(test)]
        if let Some(app) = app_any.downcast_ref::<tauri::AppHandle<tauri::test::MockRuntime>>() {
            return tauri::Manager::try_state::<Arc<crate::daemon::DaemonClient>>(app)
                .map(|state| Arc::new(state.inner().with_lifecycle::<RegisteredLifecycle>()));
        }
        None
    }
}

static HOST_HOOKS: FerryxDesktopHooks = FerryxDesktopHooks;
static INSTALLED: Once = Once::new();

/// Ensures the desktop app-shell callbacks are registered with `ferryx-browser-desktop`.
pub(crate) fn ensure_installed() {
    INSTALLED.call_once(|| {
        ferryx_browser_desktop::hooks::register_desktop_hooks(&HOST_HOOKS);
    });
}
