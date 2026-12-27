//! `src-tauri` adapter around [`ferryx_desktop_notify::notification::DesktopNotificationActor`]
//! wiring the app's `WindowRegistry`, `AttentionNavigationQueue`, `RemoteGatewayManager`, and
//! `ServerLifecycle`-backed `DaemonClient`.

use std::ops::Deref;
use std::path::PathBuf;
use std::sync::Arc;

use ferryx_daemon_client::daemon::client::RegisteredLifecycle;
use ferryx_desktop_notify::notification::actor::{
    DesktopNotificationActor as InnerDesktopNotificationActor, NotificationWindowRouter,
    RemotePresenceHook,
};
use ferryx_notify::NavigationTarget;
use tauri::{AppHandle, Manager, Runtime};

use super::activation::NotificationActivations;
use super::settings_store;
use crate::daemon::client::{ensure_server_lifecycle_registered, DaemonClient};
use crate::window_registry;

pub use ferryx_desktop_notify::notification::actor::{
    BrowserApprovalAlert, ATTENTION_SNAPSHOT_UPDATED_EVENT, NOTIFICATION_SETTINGS_CHANGED_EVENT,
};

struct TauriNotificationWindowRouter;

impl<R: Runtime> NotificationWindowRouter<R> for TauriNotificationWindowRouter {
    fn dispatch_attention_navigation(
        &self,
        app: &AppHandle<R>,
        target: NavigationTarget,
        pane_session_id: Option<&str>,
    ) -> Option<String> {
        window_registry::dispatch_attention_navigation(app, target, pane_session_id)
    }

    fn list_session_ids(&self, app: &AppHandle<R>) -> Vec<String> {
        app.try_state::<window_registry::WindowRegistry>()
            .map(|registry| registry.list_session_ids())
            .unwrap_or_default()
    }
}

struct TauriRemotePresenceHook;

impl<R: Runtime> RemotePresenceHook<R> for TauriRemotePresenceHook {
    fn acknowledge_mobile_push(&self, app: &AppHandle<R>, session_ref: String) {
        if let Some(gw_state) = app
            .try_state::<Arc<crate::ipc::remote::RemoteGatewayManager>>()
            .and_then(|mgr| mgr.state().cloned())
        {
            tauri::async_runtime::spawn(async move {
                let _ = gw_state.acknowledge_push(&session_ref).await;
            });
        }
    }
}

/// Thread-safe handle to the running desktop notification actor, wired with `src-tauri`'s
/// window registry and embedded remote gateway hooks.
#[derive(Clone)]
pub struct DesktopNotificationActor(pub InnerDesktopNotificationActor);

impl Deref for DesktopNotificationActor {
    type Target = InnerDesktopNotificationActor;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DesktopNotificationActor {
    pub fn start<R: Runtime>(
        app: AppHandle<R>,
        daemon_client: Option<Arc<DaemonClient>>,
        activations: Arc<NotificationActivations>,
    ) -> Self {
        Self::start_with_paths(
            app,
            daemon_client,
            activations,
            settings_store::settings_path(),
            settings_store::diagnostics_path(),
        )
    }

    pub(crate) fn start_with_paths<R: Runtime>(
        app: AppHandle<R>,
        daemon_client: Option<Arc<DaemonClient>>,
        activations: Arc<NotificationActivations>,
        settings_path: Option<PathBuf>,
        diagnostics_path: Option<PathBuf>,
    ) -> Self {
        let registered_client = daemon_client.map(|client| {
            ensure_server_lifecycle_registered();
            Arc::new(client.with_lifecycle::<RegisteredLifecycle>())
        });
        Self(InnerDesktopNotificationActor::start_with_hooks(
            app,
            registered_client,
            activations,
            settings_path,
            diagnostics_path,
            Arc::new(TauriNotificationWindowRouter),
            Arc::new(TauriRemotePresenceHook),
        ))
    }
}
