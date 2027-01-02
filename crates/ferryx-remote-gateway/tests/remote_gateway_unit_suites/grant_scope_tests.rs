//! IS-11: a Machine device the owner has scoped is refused everything host-wide, through the real
//! router and however it authenticates; an unscoped one keeps its access.

use super::*;
use crate::remote::auth::DeviceAccessScope;
use tokio_tungstenite::tungstenite::Error as UpgradeError;

const BOUND: Duration = Duration::from_secs(10);

struct Gateway {
    _dir: tempfile::TempDir,
    state: Arc<RemoteGatewayState>,
    addr: SocketAddr,
    token: String,
    device_id: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Gateway {
    async fn start() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            Arc::new(crate::terminal::TerminalService::default()),
            crate::worktree::WorkspaceRegistry::new(),
            None,
            Some(dir.path().join("remote-auth.json")),
        ));
        let pin = state
            .auth_manager
            .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
            .expect("machine grant");
        let (token, device) = state
            .auth_manager
            .exchange_pairing_code(&pin, "machine")
            .expect("pair");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let router = create_remote_router(Arc::clone(&state));
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("serve");
        });
        Self {
            _dir: dir,
            state,
            addr,
            token,
            device_id: device.id,
            server,
        }
    }

    fn scope(&self) {
        self.state
            .approve_device_grant(&self.device_id, vec!["elsewhere".into()], Vec::new())
            .expect("scope");
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&'static str>,
    ) -> (u16, String) {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(BOUND)
            .build()
            .expect("client");
        let mut request = client
            .request(method, format!("http://{}{path}", self.addr))
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body);
        }
        let response = request.send().await.expect("response");
        let status = response.status().as_u16();
        (status, response.text().await.expect("body"))
    }

    /// The status of a WebSocket upgrade that carries no `Authorization` header.
    async fn upgrade(&self, path: &str) -> u16 {
        let url = format!("ws://{}{path}", self.addr);
        match tokio::time::timeout(BOUND, tokio_tungstenite::connect_async(url))
            .await
            .expect("upgrade answered")
        {
            Ok((_, response)) => response.status().as_u16(),
            Err(UpgradeError::Http(response)) => response.status().as_u16(),
            Err(error) => panic!("upgrade failed: {error}"),
        }
    }

    async fn exec_ticket(&self) -> String {
        let (status, body) = self
            .request(
                reqwest::Method::POST,
                "/api/v1/socket-ticket",
                Some(r#"{"target":"/api/v1/exec/stream"}"#),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        let ticket: serde_json::Value = serde_json::from_str(&body).expect("ticket");
        ticket["ticket"].as_str().expect("ticket").to_owned()
    }
}

#[tokio::test]
async fn a_scoped_device_cannot_search_or_read_the_hosts_agent_history() {
    let gateway = Gateway::start().await;
    let paths = [
        "/api/v1/agent-history/search?query=secret",
        "/api/v1/agent-history/read?entryKey=opaque",
    ];
    for path in paths {
        let (status, body) = gateway.request(reqwest::Method::GET, path, None).await;
        assert!(![401, 403].contains(&status), "unscoped {path}: {body}");
    }
    gateway.scope();
    for path in paths {
        let (status, body) = gateway.request(reqwest::Method::GET, path, None).await;
        assert_eq!(status, 403, "{path}: {body}");
        assert!(body.contains("SESSION_OUT_OF_DEVICE_SCOPE"), "{body}");
    }
}

#[tokio::test]
async fn a_scoped_device_gets_no_exec_or_tcp_forward_by_query_token_or_earlier_ticket() {
    let gateway = Gateway::start().await;
    let target = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("target");
    let port = target.local_addr().expect("target addr").port();
    let exec = format!("/api/v1/exec/stream?token={}", gateway.token);
    let tcp = format!("/api/v1/tunnel/tcp?port={port}&token={}", gateway.token);
    // This gateway has no machine services: 503 is what an authorized exec answers.
    assert_eq!(gateway.upgrade(&exec).await, 503);
    assert_eq!(gateway.upgrade(&tcp).await, 101);
    let ticket = gateway.exec_ticket().await;

    gateway.scope();
    assert_eq!(gateway.upgrade(&exec).await, 403);
    assert_eq!(gateway.upgrade(&tcp).await, 403);
    let ticketed = format!("/api/v1/exec/stream?ticket={ticket}");
    assert_eq!(gateway.upgrade(&ticketed).await, 403);
}

#[tokio::test]
async fn a_scoped_device_gets_no_remote_desktop() {
    let gateway = Gateway::start().await;
    let path = "/api/v1/remote-desktop/handoff/resolve";
    let (status, body) = gateway
        .request(reqwest::Method::POST, path, Some("{}"))
        .await;
    assert!(![401, 403].contains(&status), "unscoped: {status} {body}");
    gateway.scope();
    let (status, body) = gateway
        .request(reqwest::Method::POST, path, Some("{}"))
        .await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("SESSION_OUT_OF_DEVICE_SCOPE"), "{body}");
}
