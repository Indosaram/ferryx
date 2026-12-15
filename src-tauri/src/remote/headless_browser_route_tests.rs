//! The daemon's headless browser routes, through the real gateway router.
use super::tests::FakeEngine;
use super::*;
use crate::remote::auth::DevicePermission;
use crate::remote::server::create_remote_router;
use crate::remote::state::RemoteGatewayState;
use crate::terminal::TerminalService;
use crate::worktree::WorkspaceRegistry;
use axum::http::StatusCode;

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
        // The loopback browser session cookie is checked against the listener's port and peer.
        state.config.write().port = addr.port();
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
        let pin = self.state.auth_manager.create_pairing_code(permission);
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
    assert!(body.starts_with("BROWSER_FORBIDDEN:"), "{body}");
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
        assert!(body.starts_with("BROWSER_URL_SCHEME_DENIED:"), "{body}");
    }
    let (status, body) = gateway.open(Some(&control), "not a url").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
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

/// Only a paired device's tab keeps the host awake: a tab the loopback browser session opens
/// holds no lease, while a remote bearer's tab does.
#[tokio::test]
async fn only_a_remote_devices_headless_tab_holds_the_awake_lease() {
    use crate::remote::web_login::{session_cookie_name, CSRF_HEADER, WEB_EXCHANGE_PATH};
    let dir = tempfile::tempdir().unwrap();
    let service = crate::remote::server::install_test_web_login_service(dir.path());
    let gateway = Gateway::start(Some(FakeEngine::ready())).await;
    let pin = gateway
        .state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (control, device) = gateway
        .state
        .auth_manager
        .exchange_pairing_code(&pin, "Browser")
        .unwrap();
    let port = gateway.state.config.read().port;
    let minted = service.mint_ticket(&device.id, port).unwrap();
    let exchanged = gateway
        .client
        .post(format!("{}{WEB_EXCHANGE_PATH}", gateway.base))
        .header(reqwest::header::ORIGIN, &gateway.base)
        .json(&serde_json::json!({ "ticket": minted.ticket }))
        .send()
        .await
        .unwrap();
    assert_eq!(exchanged.status().as_u16(), 200);
    let cookie_prefix = format!("{}=", session_cookie_name(port));
    let cookie = exchanged
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with(&cookie_prefix))
        .and_then(|value| value.split(';').next())
        .expect("port-named session cookie")
        .to_owned();
    let session: serde_json::Value = exchanged.json().await.unwrap();
    let csrf = session["csrfToken"].as_str().unwrap().to_owned();

    let by_cookie = gateway
        .client
        .post(format!("{}/api/v1/browser/sessions", gateway.base))
        .header(reqwest::header::COOKIE, &cookie)
        .header(reqwest::header::ORIGIN, &gateway.base)
        .header(CSRF_HEADER, &csrf)
        .json(&serde_json::json!({ "url": "https://example.com" }))
        .send()
        .await
        .unwrap();
    let status = by_cookie.status().as_u16();
    let body = by_cookie.text().await.unwrap();
    assert_eq!(status, 201, "{body}");
    assert_eq!(gateway.list(&control).await.len(), 1);
    assert_eq!(
        gateway.state.activity_lease.sockets(),
        0,
        "the loopback browser session's tab must not keep the host awake"
    );

    let (status, body) = gateway.open(Some(&control), "https://example.com").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(gateway.list(&control).await.len(), 2);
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
    assert!(body.starts_with("BROWSER_ENGINE_NOT_INSTALLED:"), "{body}");
    assert!(body.contains("/api/v1/browser/engine/install"), "{body}");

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
    assert!(
        body.starts_with("BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED:"),
        "{body}"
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
    assert!(body.starts_with("BROWSER_UNAVAILABLE:"), "{body}");
}
