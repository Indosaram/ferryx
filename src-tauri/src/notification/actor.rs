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

/// Clicks on a paired pane's banner, against the app's real windows.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::daemon::protocol::{
        DaemonRemoteEvent, DaemonRequest, DaemonResponse, DAEMON_EVENT_TERMINAL_BELL,
        DAEMON_PROTOCOL_VERSION, HANDSHAKE_FULL_CAPABILITIES_V1,
    };
    use ferryx_notify::{AttentionSnapshot, NotificationSettings};
    use std::time::Duration;
    use tauri::Listener;
    use tokio::sync::{mpsc, oneshot};

    fn paired_descriptor(proxy_id: &str) -> crate::terminal::paired_daemon::Descriptor {
        let epoch = crate::scoped_contracts::Epoch(1);
        crate::terminal::paired_daemon::Descriptor {
            host_id: "omarchy".into(),
            generation: epoch,
            target: crate::remote::machine_protocol::RemoteTerminalTarget {
                machine_id: "machine-1".into(),
                daemon_epoch: epoch,
                session_id: proxy_id.replace("daemon-session:p", "owner-"),
            },
            after_sequence: None,
        }
    }

    /// A daemon that names the owner of every paired pane. Each lookup is reported with a sender,
    /// and its answer waits until that sender is used or dropped.
    fn paired_daemon(
        socket: &std::path::Path,
    ) -> (
        tokio::task::JoinHandle<()>,
        mpsc::UnboundedReceiver<(String, oneshot::Sender<()>)>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let (lookup_tx, lookups) = mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let lookup_tx = lookup_tx.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let response = match serde_json::from_str::<DaemonRequest>(&line) {
                            Ok(DaemonRequest::Handshake { .. }) => serde_json::json!({
                                "type": "handshakeOk",
                                "version": DAEMON_PROTOCOL_VERSION,
                                "pid": 1,
                                "epoch": 1,
                                "capabilities": [
                                    HANDSHAKE_FULL_CAPABILITIES_V1,
                                    "pairedHostInventoryV1"
                                ]
                            }),
                            Ok(DaemonRequest::PairedTerminalDescriptor { session_id }) => {
                                let descriptor = Some(paired_descriptor(&session_id));
                                let (answer, answered) = oneshot::channel();
                                let _ = lookup_tx.send((session_id, answer));
                                let _ = answered.await;
                                serde_json::to_value(DaemonResponse::PairedTerminalDescriptorOk {
                                    descriptor,
                                })
                                .unwrap()
                            }
                            _ => break,
                        };
                        let line = format!("{response}\n");
                        if writer.write_all(line.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (server, lookups)
    }

    /// An app with the windows "main", focused last, and "ws-test", and the windows clicks open.
    fn two_windows() -> (
        tauri::App<tauri::test::MockRuntime>,
        mpsc::UnboundedReceiver<&'static str>,
    ) {
        let registry = window_registry::WindowRegistry::default();
        registry.note_focused("main");
        let queue = window_registry::AttentionNavigationQueue::default();
        let app = tauri::test::mock_builder()
            .manage(registry)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (navigated_tx, navigated) = mpsc::unbounded_channel();
        for label in ["main", "ws-test"] {
            queue.mark_ready(label);
            let window =
                tauri::WebviewWindowBuilder::new(&app, label, tauri::WebviewUrl::default())
                    .build()
                    .unwrap();
            let navigated_tx = navigated_tx.clone();
            window.listen(window_registry::ATTENTION_NAVIGATE_EVENT, move |_| {
                let _ = navigated_tx.send(label);
            });
        }
        app.manage(queue);
        (app, navigated)
    }

    async fn next<T>(events: &mut mpsc::UnboundedReceiver<T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("an event arrives")
            .expect("the channel is open")
    }

    fn session_click(host_id: &str, session_id: &str) -> NavigationTarget {
        NavigationTarget::Session {
            host_id: host_id.into(),
            backend_session_id: session_id.into(),
            workspace_hint: None,
        }
    }

    #[tokio::test]
    async fn a_click_finds_the_window_of_a_pane_that_raised_no_alert_yet() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        let (server, lookups) = paired_daemon(&socket);
        drop(lookups);
        let (app, mut navigated) = two_windows();
        window_registry::record_owner(app.handle(), "daemon-session:p1", "ws-test");
        window_registry::record_owner(app.handle(), "daemon-session:p2", "main");
        let actor = DesktopNotificationActor::start_with_paths(
            app.handle().clone(),
            Some(Arc::new(DaemonClient::new_with_socket(socket))),
            Arc::new(NotificationActivations::new()),
            None,
            None,
        );

        actor.handle_os_click(session_click("omarchy", "owner-1"));
        assert_eq!(next(&mut navigated).await, "ws-test");
        server.abort();
    }

    #[tokio::test]
    async fn a_pane_is_looked_up_when_a_window_shows_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        let (server, mut lookups) = paired_daemon(&socket);
        let (app, _navigated) = two_windows();
        app.manage(DesktopNotificationActor::start_with_paths(
            app.handle().clone(),
            Some(Arc::new(DaemonClient::new_with_socket(socket))),
            Arc::new(NotificationActivations::new()),
            None,
            None,
        ));

        window_registry::record_viewer(app.handle(), "daemon-session:p1", "ws-test");
        assert_eq!(next(&mut lookups).await.0, "daemon-session:p1");
        server.abort();
    }

    #[tokio::test]
    async fn a_click_on_an_attached_pane_needs_no_answer_from_the_daemon() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        // Connections are queued by the listener and never answered.
        let _listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (app, mut navigated) = two_windows();
        let actor = DesktopNotificationActor::start_with_paths(
            app.handle().clone(),
            Some(Arc::new(DaemonClient::new_with_socket(socket))),
            Arc::new(NotificationActivations::new()),
            None,
            None,
        );
        app.manage(actor.clone());

        actor.learn_paired_owner("daemon-session:p1", &paired_descriptor("daemon-session:p1"));
        window_registry::record_viewer(app.handle(), "daemon-session:p1", "ws-test");
        actor.handle_os_click(session_click("omarchy", "owner-1"));
        assert_eq!(next(&mut navigated).await, "ws-test");
    }

    #[tokio::test]
    async fn a_click_that_waited_for_an_owner_does_not_undo_a_later_one() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("daemon.sock");
        let (server, mut lookups) = paired_daemon(&socket);
        let settings_path = dir.path().join("notification-settings.json");
        let mut settings = NotificationSettings::default();
        settings.terminal_bell = true;
        settings_store::save_settings_to_path(&settings_path, &settings).unwrap();
        let (app, mut navigated) = two_windows();
        window_registry::record_owner(app.handle(), "daemon-session:p1", "ws-test");
        window_registry::record_owner(app.handle(), "local-1", "main");
        let (filed_tx, mut filed) = mpsc::unbounded_channel();
        app.listen(ATTENTION_SNAPSHOT_UPDATED_EVENT, move |event| {
            let snapshot: AttentionSnapshot = serde_json::from_str(event.payload()).unwrap();
            if !snapshot.items.is_empty() {
                let _ = filed_tx.send(());
            }
        });
        let actor = DesktopNotificationActor::start_with_paths(
            app.handle().clone(),
            Some(Arc::new(DaemonClient::new_with_socket(socket))),
            Arc::new(NotificationActivations::new()),
            Some(settings_path),
            None,
        );

        actor.ingest_remote_event(DaemonRemoteEvent {
            event: DAEMON_EVENT_TERMINAL_BELL.into(),
            payload: serde_json::json!({ "sessionId": "daemon-session:p1" }),
        });
        let _bell_lookup = next(&mut lookups).await;
        actor.handle_os_click(session_click("omarchy", "owner-1"));
        let (_, answer_click) = next(&mut lookups).await;
        actor.handle_os_click(session_click("local", "local-1"));
        assert_eq!(next(&mut navigated).await, "main");

        // The first click's lookup also files the held bell, which tells that it was answered.
        let _ = answer_click.send(());
        next(&mut filed).await;
        actor.handle_os_click(session_click("local", "local-1"));
        assert_eq!(next(&mut navigated).await, "main");
        server.abort();
    }
}
