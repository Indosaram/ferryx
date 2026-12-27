//! The daemon's headless browser routes, through the real gateway router.
use super::tests::FakeEngine;
use super::*;
use crate::remote::auth::DevicePermission;
use crate::remote::browser_backend::{DesktopScope, RemoteBrowserError};
use crate::remote::protocol::RemoteActiveDesktopSelection;
use crate::remote::server::{browser_scope_of, create_remote_router};
use crate::remote::state::RemoteGatewayState;
use crate::terminal::TerminalService;
use crate::worktree::WorkspaceRegistry;
use axum::http::StatusCode;
use std::sync::Arc;

struct Gateway {
    state: Arc<RemoteGatewayState>,
    base: String,
    client: reqwest::Client,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl Gateway {
    async fn start(engine: Option<Arc<FakeEngine>>) -> Self {
        let state = RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
        );
        let state = Arc::new(match engine {
            Some(engine) => state.with_headless_browser(HeadlessBrowserBackend::new(engine)),
            None => state,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let router = create_remote_router(Arc::clone(&state));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await;
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        Self {
            state,
            base,
            client,
            stop: Some(stop),
        }
    }

    fn token(&self, permission: DevicePermission) -> String {
        let pin = self.state.auth_manager.issue_mirror_test_grant(permission);
        self.state
            .auth_manager
            .exchange_pairing_code(&pin, "headless-test")
            .unwrap()
            .0
    }

    async fn open(&self, token: Option<&str>, url: &str) -> (StatusCode, String) {
        let mut request = self
            .client
            .post(format!("{}/api/v1/browser/sessions", self.base))
            .json(&serde_json::json!({ "url": url }));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.unwrap();
        (
            StatusCode::from_u16(response.status().as_u16()).unwrap(),
            response.text().await.unwrap(),
        )
    }

    async fn list(&self, token: &str) -> Vec<serde_json::Value> {
        self.client
            .get(format!("{}/api/v1/browser/sessions", self.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn install(&self, token: &str) -> (StatusCode, String) {
        let response = self
            .client
            .post(format!("{}/api/v1/browser/engine/install", self.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        (
            StatusCode::from_u16(response.status().as_u16()).unwrap(),
            response.text().await.unwrap(),
        )
    }

    async fn engine_status(&self, token: &str) -> serde_json::Value {
        self.client
            .get(format!("{}/api/v1/browser/engine", self.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn close(&self, token: &str, browser_id: &str) -> (StatusCode, String) {
        let response = self
            .client
            .delete(format!(
                "{}/api/v1/browser/sessions/{browser_id}",
                self.base
            ))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        (
            StatusCode::from_u16(response.status().as_u16()).unwrap(),
            response.text().await.unwrap(),
        )
    }
}

/// A headless browser route's structured refusal: its `(code, details)`.
fn refusal(body: &str) -> (String, serde_json::Value) {
    let parsed: serde_json::Value = serde_json::from_str(body).expect("a JSON refusal");
    let error = &parsed["error"];
    (
        error["code"].as_str().expect("a typed code").to_owned(),
        error["details"].clone(),
    )
}

#[tokio::test]
async fn opening_a_headless_tab_needs_a_control_device() {
    let gateway = Gateway::start(Some(FakeEngine::ready())).await;
    assert_eq!(
        gateway.open(None, "https://example.com").await.0,
        StatusCode::UNAUTHORIZED
    );
    let viewer = gateway.token(DevicePermission::View);
    let (status, body) = gateway.open(Some(&viewer), "https://example.com").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(refusal(&body).0, "BROWSER_FORBIDDEN", "{body}");
    assert_eq!(gateway.install(&viewer).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_remote_caller_cannot_open_a_local_or_script_url() {
    let engine = FakeEngine::ready();
    let gateway = Gateway::start(Some(engine.clone())).await;
    let control = gateway.token(DevicePermission::Control);
    for url in ["file:///etc/passwd", "javascript:alert(1)"] {
        let (status, body) = gateway.open(Some(&control), url).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{url}");
        assert_eq!(refusal(&body).0, "BROWSER_URL_SCHEME_DENIED", "{body}");
    }
    let (status, body) = gateway.open(Some(&control), "not a url").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(refusal(&body).0, "BROWSER_INVALID_REQUEST", "{body}");
    assert!(engine.opened.lock().is_empty());
    assert_eq!(gateway.state.activity_lease.sockets(), 0);
}

#[tokio::test]
async fn a_headless_tab_is_shared_without_a_desktop_and_holds_the_lease_while_open() {
    let gateway = Gateway::start(Some(FakeEngine::ready())).await;
    let control = gateway.token(DevicePermission::Control);
    let (status, body) = gateway.open(Some(&control), "https://example.com").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let opened: serde_json::Value = serde_json::from_str(&body).unwrap();
    let browser_id = opened["browserId"].as_str().unwrap().to_string();
    assert!(browser_id.starts_with("headless-"));
    assert_eq!(gateway.state.activity_lease.sockets(), 1);

    let listed = gateway.list(&control).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["browserId"], browser_id.as_str());

    let closed = gateway
        .client
        .delete(format!(
            "{}/api/v1/browser/sessions/{browser_id}",
            gateway.base
        ))
        .bearer_auth(&control)
        .send()
        .await
        .unwrap();
    assert_eq!(closed.status().as_u16(), 204);
    assert_eq!(gateway.state.activity_lease.sockets(), 0);
    assert!(gateway.list(&control).await.is_empty());
}

/// A paired device's tab keeps the host awake.
#[tokio::test]
async fn a_remote_devices_headless_tab_holds_the_awake_lease() {
    let gateway = Gateway::start(Some(FakeEngine::ready())).await;
    let control = gateway.token(DevicePermission::Control);
    assert_eq!(gateway.state.activity_lease.sockets(), 0);

    let (status, body) = gateway.open(Some(&control), "https://example.com").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(gateway.list(&control).await.len(), 1);
    assert_eq!(gateway.state.activity_lease.sockets(), 1);
}

#[tokio::test]
async fn a_missing_engine_is_refused_until_the_explicit_install_finishes() {
    let engine = FakeEngine::with_readiness(Err(RemoteBrowserError::EngineNotInstalled {
        installable: true,
    }));
    let gateway = Gateway::start(Some(engine.clone())).await;
    let control = gateway.token(DevicePermission::Control);
    let (status, body) = gateway.open(Some(&control), "https://example.com").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let (code, details) = refusal(&body);
    assert_eq!(code, "BROWSER_ENGINE_NOT_INSTALLED", "{body}");
    assert_eq!(details["installable"], true, "{body}");
    assert!(body.contains("/api/v1/browser/engine/install"), "{body}");
    let status = gateway.engine_status(&control).await;
    assert_eq!(
        status,
        serde_json::json!({ "ready": false, "installing": false, "lastInstall": null })
    );

    let mut events = gateway.state.event_tx.subscribe();
    let (status, body) = gateway.install(&control).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let mut progress = Vec::new();
    loop {
        let message: serde_json::Value =
            serde_json::from_str(&events.recv().await.unwrap()).unwrap();
        match message["event"].as_str() {
            Some(ENGINE_INSTALL_PROGRESS_EVENT) => progress.push(message["payload"].clone()),
            Some(ENGINE_INSTALL_FINISHED_EVENT) => {
                assert_eq!(message["payload"]["ok"], true);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(progress.last().unwrap()["receivedBytes"], 100);
    // A phone whose events socket missed all of it reads the same outcome.
    let status = gateway.engine_status(&control).await;
    assert_eq!(
        status,
        serde_json::json!({ "ready": true, "installing": false, "lastInstall": { "ok": true } })
    );

    let (status, body) = gateway.open(Some(&control), "https://example.com").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = gateway.install(&control).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["started"],
        false
    );
}

#[tokio::test]
async fn an_engine_that_cannot_paint_off_screen_is_a_typed_refusal() {
    let engine = FakeEngine::with_readiness(Err(RemoteBrowserError::EngineOffscreenUnsupported {
        installed: Some("156.2.0-ferryx.2".into()),
        required: "156.2.0-ferryx.3".into(),
    }));
    let gateway = Gateway::start(Some(engine.clone())).await;
    let control = gateway.token(DevicePermission::Control);
    let (status, body) = gateway.open(Some(&control), "https://example.com").await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    let (code, details) = refusal(&body);
    assert_eq!(code, "BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED", "{body}");
    assert_eq!(
        details,
        serde_json::json!({
            "installable": false,
            "installedVersion": "156.2.0-ferryx.2",
            "requiredVersion": "156.2.0-ferryx.3",
        })
    );
    assert!(
        body.contains("requires engine >= 156.2.0-ferryx.3"),
        "{body}"
    );
    let (status, body) = gateway.install(&control).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    assert!(engine.opened.lock().is_empty());
}

#[tokio::test]
async fn a_gateway_without_a_headless_browser_refuses_to_open_one() {
    let gateway = Gateway::start(None).await;
    let control = gateway.token(DevicePermission::Control);
    let (status, body) = gateway.open(Some(&control), "https://example.com").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refusal(&body).0, "BROWSER_UNAVAILABLE", "{body}");
}

/// A desktop app that attaches publishes its own workspace scope. Headless tabs opened before it
/// keep their own scope: they stay listed, and closing one still ends its engine tab and lease.
#[tokio::test]
async fn headless_tabs_stay_listed_and_closable_once_a_desktop_publishes_its_scope() {
    let engine = FakeEngine::ready();
    let gateway = Gateway::start(Some(engine.clone())).await;
    let control = gateway.token(DevicePermission::Control);
    let (status, body) = gateway.open(Some(&control), "https://example.com").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let opened: serde_json::Value = serde_json::from_str(&body).unwrap();
    let browser_id = opened["browserId"].as_str().unwrap().to_string();
    assert_eq!(gateway.state.activity_lease.sockets(), 1);

    let selection = RemoteActiveDesktopSelection {
        workspace_id: Some("ws-1".into()),
        worktree_slug: Some("main".into()),
        ..Default::default()
    };
    gateway.state.set_active_selection(selection);
    let desktop = DesktopScope {
        workspace_id: "ws-1".into(),
        worktree_slug: "main".into(),
    };
    assert_eq!(browser_scope_of(&gateway.state, "gui-1"), Some(desktop));
    assert_eq!(
        browser_scope_of(&gateway.state, &browser_id),
        Some(headless_scope())
    );
    let listed = gateway.list(&control).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["browserId"], browser_id.as_str());

    let (status, body) = gateway.close(&control, &browser_id).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let tab = engine.opened.lock()[0].0.clone();
    assert_eq!(*engine.closed.lock(), [tab]);
    assert_eq!(gateway.state.activity_lease.sockets(), 0);
    assert!(gateway.list(&control).await.is_empty());
}

/// The close route takes only the id of a tab the headless browser opened.
#[tokio::test]
async fn closing_a_tab_the_headless_browser_does_not_own_is_not_found() {
    let engine = FakeEngine::ready();
    let gateway = Gateway::start(Some(engine.clone())).await;
    let control = gateway.token(DevicePermission::Control);
    for browser_id in ["gui-1", "headless-unknown"] {
        let (status, body) = gateway.close(&control, browser_id).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{browser_id}: {body}");
        assert_eq!(refusal(&body).0, "BROWSER_NOT_FOUND", "{body}");
    }
    assert!(engine.closed.lock().is_empty());
}

/// A daemon's headless tab, end to end: the engine's off-screen frame lands in the tab's copy
/// (`headless_osr`, which `cef_engine::read_events` feeds from each `osr-buffer` and `osr-frame`
/// line), and a viewer subscribed on the tab's browser socket receives that page as a
/// screencast frame. A frame that never reaches the socket fails here.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn an_off_screen_frame_reaches_a_subscribed_viewer_socket() {
    use crate::browser::cef_engine::headless_osr;
    use crate::remote::browser_protocol::{decode_binary_frame, BrowserImageFormat};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let engine = FakeEngine::ready();
    *engine.frame_source.lock() = Some(Box::new(super::cef::offscreen_frame));
    let gateway = Gateway::start(Some(engine.clone())).await;
    let control = gateway.token(DevicePermission::Control);
    let (status, body) = gateway.open(Some(&control), "https://example.com").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let opened: serde_json::Value = serde_json::from_str(&body).unwrap();
    let browser_id = opened["browserId"].as_str().unwrap().to_string();
    let tab = engine.opened.lock()[0].0.clone();

    // The engine announces a 2x2 buffer of one slot, then a frame that paints all of it red.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ferryx-osr-route-test");
    std::fs::write(&path, [0u8, 0, 255, 255].repeat(4)).unwrap();
    headless_osr::set_buffer(&tab, 1, 2, 2, 8, 1, path.to_str().unwrap()).unwrap();
    let whole = ferryx_browser_engine_protocol::Rect {
        x: 0,
        y: 0,
        width: 2,
        height: 2,
    };
    assert!(headless_osr::present(&tab, 1, 0, &[whole]));

    let ticket: serde_json::Value = gateway
        .client
        .post(format!("{}/api/v1/socket-ticket", gateway.base))
        .bearer_auth(&control)
        .json(&serde_json::json!({ "target": format!("/api/v1/browser/{browser_id}") }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ticket = ticket["ticket"].as_str().expect("a socket ticket");
    let address = gateway.base.trim_start_matches("http://");
    let url = format!("ws://{address}/api/v1/browser/{browser_id}?ticket={ticket}");
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let subscribe = serde_json::json!({
        "type": "browserSubscribe",
        "requestId": "sub-1",
        "viewerInstanceId": "viewer-1",
        "options": { "format": "png", "intervalMs": 50, "maxEdge": 2048 },
    });
    socket
        .send(Message::Text(subscribe.to_string().into()))
        .await
        .unwrap();

    // The hello and the subscription answer come first; the frame follows within the deadline.
    let mut replies = Vec::new();
    let frame = loop {
        let message = tokio::time::timeout(std::time::Duration::from_secs(10), socket.next())
            .await
            .unwrap_or_else(|_| panic!("no screencast frame within the deadline: {replies:?}"))
            .expect("the browser socket stays open")
            .unwrap();
        match message {
            Message::Binary(bytes) => {
                break decode_binary_frame(&bytes).expect("a screencast frame")
            }
            Message::Text(text) => {
                let reply: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_ne!(reply["type"], "browserError", "{reply}");
                replies.push(reply);
            }
            _ => {}
        }
    };
    let types: Vec<_> = replies.iter().map(|reply| reply["type"].clone()).collect();
    assert_eq!(types, ["browserHello", "browserSubscribed"]);
    assert_eq!(frame.format, BrowserImageFormat::Png);
    let page = image::load_from_memory(&frame.image_bytes)
        .unwrap()
        .to_rgb8();
    assert_eq!(page.dimensions(), (2, 2));
    assert!(page.pixels().all(|pixel| pixel.0 == [255, 0, 0]));

    drop(socket);
    headless_osr::forget(&tab);
}

type EventsSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Reads the next event of an events socket, within a bounded wait.
async fn next_event(socket: &mut EventsSocket) -> serde_json::Value {
    use futures_util::StreamExt;
    let message = tokio::time::timeout(std::time::Duration::from_secs(10), socket.next())
        .await
        .expect("an event within the deadline")
        .expect("the events socket stays open")
        .unwrap();
    serde_json::from_str(message.to_text().unwrap()).unwrap()
}

/// An account phone is a Machine-scope device: its `/api/v1/events` socket carries the machine
/// event domain only, never the mirror's `event_tx`. The engine install's progress and outcome
/// must reach it there, or its install card would wait forever.
#[tokio::test]
async fn a_machine_scope_events_socket_hears_the_engine_install() {
    use crate::remote::auth::DeviceAccessScope;
    let (root, owner, token) = ferryx_foundation::blocking::run_blocking(|| {
        let root = tempfile::tempdir().unwrap();
        let owner = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("config")),
            Some(root.path().join("auth")),
        );
        let auth = &owner.remote_state().auth_manager;
        let pin = auth
            .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
            .unwrap();
        let (token, _) = auth.exchange_pairing_code(&pin, "account-phone").unwrap();
        Ok((root, owner, token))
    })
    .await
    .unwrap();
    let state = owner.remote_state().clone();
    let engine = FakeEngine::with_readiness(Err(RemoteBrowserError::EngineNotInstalled {
        installable: true,
    }));
    state.set_headless_browser(HeadlessBrowserBackend::new(engine));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    let router = create_remote_router(state.clone());
    tasks.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let ticket: serde_json::Value = client
        .post(format!("http://{address}/api/v1/socket-ticket"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "target": "/api/v1/events" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ticket = ticket["ticket"].as_str().expect("a socket ticket");
    let url = format!("ws://{address}/api/v1/events?ticket={ticket}");
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    // The subscription boundary: the socket forwards every event published after it.
    next_event(&mut socket).await;

    let installed = client
        .post(format!("http://{address}/api/v1/browser/engine/install"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(installed.status().as_u16(), 202);
    let mut progress = Vec::new();
    let finished = loop {
        let event = next_event(&mut socket).await;
        match event["type"].as_str() {
            Some(ENGINE_INSTALL_PROGRESS_EVENT) => progress.push(event["payload"].clone()),
            Some(ENGINE_INSTALL_FINISHED_EVENT) => break event,
            _ => {}
        }
    };
    assert_eq!(finished["payload"], serde_json::json!({ "ok": true }));
    // Only a new tenth of the download reaches the machine domain: 50% and 100% here.
    let received: Vec<_> = progress
        .iter()
        .map(|p| p["receivedBytes"].clone())
        .collect();
    assert_eq!(received, [50, 100]);

    drop(socket);
    let events = state.machine_services.as_ref().unwrap();
    let mut subscriptions = events.workspaces.machine_events.subscription_count();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        subscriptions.wait_for(|count| *count == 0),
    )
    .await
    .unwrap()
    .unwrap();
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    owner.tunnel_dispatch.stop_background_tasks().await;
    drop((state, owner));
    ferryx_foundation::blocking::run_blocking(move || {
        root.close().unwrap();
        Ok(())
    })
    .await
    .unwrap();
}

/// The phone offers a new tab only when the host advertises it: to a Control device of a daemon
/// that serves headless tabs, never to a viewer nor where no headless browser exists.
#[tokio::test]
async fn only_a_control_device_of_a_headless_host_is_offered_new_tabs() {
    async fn advertised(gateway: &Gateway, token: &str) -> bool {
        let body: serde_json::Value = gateway
            .client
            .get(format!("{}/api/v1/capabilities", gateway.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        body["capabilities"]
            .as_array()
            .expect("a capability list")
            .iter()
            .any(|name| name == HEADLESS_BROWSER_CAPABILITY)
    }
    let headless = Gateway::start(Some(FakeEngine::ready())).await;
    assert!(advertised(&headless, &headless.token(DevicePermission::Control)).await);
    assert!(!advertised(&headless, &headless.token(DevicePermission::View)).await);
    let plain = Gateway::start(None).await;
    assert!(!advertised(&plain, &plain.token(DevicePermission::Control)).await);
}

#[tokio::test]
async fn open_route_reports_profile_id_login_state_and_conflict_when_desktop_owns_profile() {
    use crate::browser::profile_lock::{ProfileOwnerKind, ProfileOwnerLock};
    use crate::daemon::protocol::AppSeenState;

    let root = tempfile::tempdir().unwrap();
    let engine = FakeEngine::ready();
    let backend = HeadlessBrowserBackend::with_data_root(engine.clone(), root.path().to_path_buf());
    backend.set_app_seen_override(Some(AppSeenState::Aware));

    // Seed legacy `remote-headless` with data so GET /api/v1/browser/profiles lists "Headless".
    let legacy_dir = headless_profile_dir(root.path());
    std::fs::create_dir_all(&legacy_dir).unwrap();
    std::fs::write(legacy_dir.join("Local State"), b"{}").unwrap();

    let state = Arc::new(
        RemoteGatewayState::new(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
        )
        .with_headless_browser(Arc::clone(&backend)),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let router = create_remote_router(Arc::clone(&state));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = stopped.await;
        })
        .await;
    });

    let pin = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&pin, "profile-route-test")
        .unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. GET /api/v1/browser/profiles lists Default + legacy "Headless" with no filesystem paths.
    let profiles_resp: serde_json::Value = client
        .get(format!("{base}/api/v1/browser/profiles"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let profiles = profiles_resp["profiles"].as_array().unwrap();
    assert!(profiles.iter().any(|p| p["id"] == "default"));
    assert!(profiles
        .iter()
        .any(|p| p["id"] == HEADLESS_PROFILE_ID && p["name"] == "Headless"));
    let profiles_raw = profiles_resp.to_string();
    assert!(
        !profiles_raw.contains(root.path().to_str().unwrap()),
        "profile listing must never leak filesystem paths"
    );

    // 2. Opening a real Chromium profile returns loginState: "shared".
    let shared_resp = client
        .post(format!("{base}/api/v1/browser/sessions"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "url": "https://example.com",
            "profileId": "work",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(shared_resp.status().as_u16(), 201);
    let shared_body: serde_json::Value = shared_resp.json().await.unwrap();
    assert_eq!(shared_body["profileId"], "work");
    assert_eq!(shared_body["loginState"], "shared");

    // 3. Opening a system-webview tab headlessly returns loginState: "separate".
    let separate_resp = client
        .post(format!("{base}/api/v1/browser/sessions"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "url": "https://example.org",
            "profileId": "work",
            "engineHint": "system",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(separate_resp.status().as_u16(), 201);
    let separate_body: serde_json::Value = separate_resp.json().await.unwrap();
    assert_eq!(separate_body["profileId"], "work");
    assert_eq!(separate_body["loginState"], "separate");

    // 4. When desktop holds `<profile dir>/ferryx-owner.lock`, POST returns 409 BROWSER_PROFILE_IN_USE.
    let personal_dir = crate::browser::data_paths::cef_profile_dir(root.path(), "personal");
    let _desktop_lock =
        ProfileOwnerLock::try_acquire(&personal_dir, ProfileOwnerKind::Desktop, Some(9090))
            .unwrap();
    let conflict_resp = client
        .post(format!("{base}/api/v1/browser/sessions"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "url": "https://example.net",
            "profileId": "personal",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict_resp.status().as_u16(), 409);
    let conflict_text = conflict_resp.text().await.unwrap();
    let (code, details) = refusal(&conflict_text);
    assert_eq!(code, "BROWSER_PROFILE_IN_USE", "{conflict_text}");
    assert_eq!(details["profileId"], "personal");
    assert_eq!(details["owner"], "desktop");

    let _ = stop.send(());
}
