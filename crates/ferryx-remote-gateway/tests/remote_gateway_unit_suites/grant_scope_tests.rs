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

/// Push sends are counted where they are queued, so the sender only needs to exist: nothing
/// listens on its base URL.
fn install_apns(state: &RemoteGatewayState) {
    let key = jwt_simple::algorithms::ES256KeyPair::generate()
        .to_pem()
        .expect("key");
    state
        .push
        .install_apns_for_test(Arc::new(crate::remote::apns::ApnsSender::for_test(
            crate::remote::apns::ApnsCredentials::for_test(key, "HLC2K69Y8G", "5DUM8WPB4C"),
            "com.ferryx.mobile".to_string(),
            reqwest::Client::builder()
                .no_proxy()
                .timeout(BOUND)
                .build()
                .expect("client"),
            "http://127.0.0.1:9".to_string(),
        )));
}

fn subscribe(state: &RemoteGatewayState, device_id: &str, token: &str) {
    state
        .push
        .store
        .subscribe_apns(
            device_id,
            token,
            crate::remote::apns::ApnsEnvironment::Sandbox,
            true,
        )
        .expect("subscribe");
    state
        .push
        .store
        .set_device_seal_key(
            device_id,
            Some("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8".to_string()),
        )
        .expect("seal key");
}

/// Subscribes the gateway's Machine phone and a second one, neither scoped yet, and returns
/// the second's id.
fn two_subscribed_phones(gateway: &Gateway) -> String {
    let state = &gateway.state;
    install_apns(state);
    *state.machine_owned_override.write() = Some(Arc::new(|_| true));
    let pin = state
        .auth_manager
        .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
        .expect("machine grant");
    let (_, other) = state
        .auth_manager
        .exchange_pairing_code(&pin, "unscoped")
        .expect("pair");
    subscribe(state, &gateway.device_id, &"a".repeat(64));
    subscribe(state, &other.id, &"b".repeat(64));
    other.id
}

fn grant_sessions(gateway: &Gateway, sessions: &[&str]) {
    gateway
        .state
        .approve_device_grant(
            &gateway.device_id,
            Vec::new(),
            sessions.iter().map(|id| id.to_string()).collect(),
        )
        .expect("scope");
}

fn error_edge(
    session_ref: &str,
    episode: &str,
) -> ferryx_hub_proto::supervisor::push_policy::AttentionEdge {
    ferryx_hub_proto::supervisor::push_policy::AttentionEdge {
        session_ref: session_ref.into(),
        episode_id: episode.into(),
        kind: ferryx_hub_proto::supervisor::push_policy::AlertKind::Error,
        turn_duration_ms: None,
    }
}

#[tokio::test]
async fn an_already_subscribed_scoped_device_is_pushed_only_what_its_grant_covers() {
    use ferryx_hub_proto::supervisor::push_policy::{ChatReplyPush, ReportPush};
    let gateway = Gateway::start().await;
    two_subscribed_phones(&gateway);
    let state = &gateway.state;
    let actor = state.push_actor();
    let now = std::time::Instant::now();
    let report = ReportPush {
        title: "Goal done".into(),
        body: "Report".into(),
        url: "/?panel=goal",
    };
    let chat = ChatReplyPush {
        thread_id: "thread".into(),
        title: "Supervisor replied",
        body: "Done".into(),
        url: "/?panel=chat".into(),
        turn: Duration::from_secs(90),
    };
    let decide = |refs: &[&str], episode: &str| {
        let refs: Vec<String> = refs.iter().map(|id| id.to_string()).collect();
        let episode = episode.to_string();
        async move { actor.dispatch_decision(state, &refs, episode, now).await }
    };

    assert_eq!(decide(&["local:out"], "d0").await, 2);

    grant_sessions(&gateway, &["in", "batch-in"]);
    assert_eq!(decide(&["local:out"], "d1").await, 1);
    assert_eq!(decide(&["local:in"], "d2").await, 2);
    assert_eq!(
        actor
            .dispatch_attention(state, error_edge("local:out", "a1"), now)
            .await,
        1
    );
    assert_eq!(
        actor
            .dispatch_attention(
                state,
                error_edge("local:in", "a2"),
                now + Duration::from_secs(60)
            )
            .await,
        2
    );
    assert_eq!(
        actor
            .dispatch_goal_report(state, "goal", "completed", &report, now)
            .await,
        1
    );
    assert_eq!(actor.dispatch_chat_reply(state, &chat, now).await, 1);
    assert_eq!(
        actor
            .dispatch_vault_approval(state, "vault".into(), "Approve?".into(), now)
            .await,
        1
    );

    // A batched decision names only granted sessions: only those have anything to withdraw.
    assert_eq!(
        decide(&["local:batch-in", "local:batch-out"], "d3").await,
        2
    );
    // The scoped phone holds `batch-in` alone, so acknowledging it withdraws that phone's
    // alert while the unscoped phone still waits on `batch-out`.
    assert_eq!(state.acknowledge_push("local:batch-in").await, 1);
    assert_eq!(state.acknowledge_push("local:batch-out").await, 1);
}

#[tokio::test]
async fn alerts_held_before_scoping_are_filtered_when_they_flush() {
    let gateway = Gateway::start().await;
    two_subscribed_phones(&gateway);
    let state = &gateway.state;
    let actor = state.push_actor();
    let now = std::time::Instant::now();
    assert_eq!(
        actor
            .dispatch_attention(state, error_edge("local:first", "e1"), now)
            .await,
        2
    );
    assert_eq!(
        actor
            .dispatch_attention(state, error_edge("local:out", "e2"), now)
            .await,
        0,
        "held by the batch window"
    );

    grant_sessions(&gateway, &["in"]);
    let flush_at = now + Duration::from_secs(31);
    for (token, sent) in [("a", 0), ("b", 1)] {
        let key = format!("apns:{}", token.repeat(64));
        assert_eq!(
            state.flush_alert_batch(&key, flush_at).await,
            sent,
            "{token}"
        );
    }
}

#[tokio::test]
async fn a_scoped_device_mutes_only_sessions_its_grant_covers() {
    let gateway = Gateway::start().await;
    let mute = |body: &'static str| {
        gateway.request(
            reqwest::Method::POST,
            "/api/v1/push/session-mute",
            Some(body),
        )
    };
    let (status, body) = mute(r#"{"sessionRef":"local:out","muted":true}"#).await;
    assert_eq!(status, 204, "unscoped: {body}");

    grant_sessions(&gateway, &["in"]);
    let (status, body) = mute(r#"{"sessionRef":"local:out","muted":false}"#).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("SESSION_OUT_OF_DEVICE_SCOPE"), "{body}");
    assert!(gateway.state.push.store.is_session_muted("local:out"));

    let (status, body) = mute(r#"{"sessionRef":"local:in","muted":true}"#).await;
    assert_eq!(status, 204, "{body}");
    assert!(gateway.state.push.store.is_session_muted("local:in"));
}

#[tokio::test]
async fn a_scoped_devices_open_panel_does_not_hold_back_the_hosts_decisions() {
    let gateway = Gateway::start().await;
    let other = two_subscribed_phones(&gateway);
    let state = &gateway.state;
    let show = || {
        gateway.request(
            reqwest::Method::POST,
            "/api/v1/push/panel-presence",
            Some(r#"{"visible":true}"#),
        )
    };
    assert_eq!(show().await.0, 204);
    assert!(
        state.panel_shown(std::time::Instant::now()),
        "unscoped counts"
    );

    // The report above is still fresh: scoping takes effect on it.
    grant_sessions(&gateway, &["in"]);
    assert!(!state.panel_shown(std::time::Instant::now()));
    assert_eq!(show().await.0, 204);
    assert!(!state.panel_shown(std::time::Instant::now()));
    assert_eq!(
        state
            .push_decision("local:out", "prompt", std::time::Instant::now())
            .await,
        1
    );

    state.set_panel_visible(&other, true);
    assert!(state.panel_shown(std::time::Instant::now()));
}
