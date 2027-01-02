//! A paired phone's `/api/v1/events` socket, through the real router: its awake lease, and the
//! grant that bounds what it is told.
//!
//! The gateway is served over in-memory connections, not kernel sockets, so the paused clock
//! only moves when every task waits and the lease window is measured exactly.

use super::*;
use crate::remote::activity_lease::HTTP_ACTIVITY_LEASE;
use axum::body::Body;
use hyper_util::rt::TokioIo;
use tokio::io::DuplexStream;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message as ClientMessage;

const SOON: Duration = Duration::from_secs(1);

/// Hands the gateway each in-memory connection a test opens.
struct MemoryListener(mpsc::Receiver<DuplexStream>);

impl axum::serve::Listener for MemoryListener {
    type Io = DuplexStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.0.recv().await {
            Some(io) => (io, SocketAddr::from(([127, 0, 0, 1], 0))),
            // The test is over: no connection comes any more.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(SocketAddr::from(([127, 0, 0, 1], 0)))
    }
}

/// The gateway's router served over in-memory connections.
struct MemoryGateway {
    connections: mpsc::Sender<DuplexStream>,
}

impl MemoryGateway {
    fn start(state: Arc<RemoteGatewayState>) -> Self {
        let (connections, accepted) = mpsc::channel(8);
        let router = create_remote_router(state);
        tokio::spawn(async move {
            let _ = axum::serve(MemoryListener(accepted), router).await;
        });
        Self { connections }
    }

    async fn connect(&self) -> DuplexStream {
        let (client, server) = tokio::io::duplex(64 * 1024);
        self.connections
            .send(server)
            .await
            .expect("the gateway accepts connections");
        client
    }

    /// One HTTP request of the paired device `token`, on a connection of its own.
    async fn request(
        &self,
        method: &str,
        path: &str,
        token: &str,
        json: Option<serde_json::Value>,
    ) -> (StatusCode, Vec<u8>) {
        let io = TokioIo::new(self.connect().await);
        let (mut sender, connection) = hyper::client::conn::http1::handshake::<_, Body>(io)
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            // A real client always sends Host, and the gateway's DNS-rebinding guard refuses a
            // request without one; loopback is the address this in-memory listener reports.
            .header(header::HOST, "127.0.0.1")
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let body = match json {
            Some(json) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(json.to_string())
            }
            None => Body::empty(),
        };
        let response = sender
            .send_request(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(Body::new(response.into_body()), usize::MAX)
            .await
            .unwrap();
        (status, body.to_vec())
    }
}

/// The live QA's path: a paired phone opens its events socket, which takes the awake lease,
/// then closes it and from then on only polls (chat history reads and panel-presence
/// heartbeats). The host is released [`HTTP_ACTIVITY_LEASE`] after the close, and the polls in
/// between neither extend the lease nor keep it.
#[tokio::test(start_paused = true)]
async fn a_closed_events_socket_releases_the_awake_lease_after_the_http_lease() {
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(crate::terminal::TerminalService::default()),
        crate::worktree::WorkspaceRegistry::new(),
    ));
    let pin = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&pin, "qa-phone")
        .unwrap();
    let mut lease = state.activity_lease.subscribe();
    let gateway = MemoryGateway::start(Arc::clone(&state));

    let target = serde_json::json!({ "target": "/api/v1/events" });
    let (status, body) = gateway
        .request("POST", "/api/v1/socket-ticket", &token, Some(target))
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let ticket: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let ticket = ticket["ticket"].as_str().expect("a socket ticket");
    let url = format!("ws://127.0.0.1/api/v1/events?ticket={ticket}");
    let (mut socket, _) = tokio_tungstenite::client_async(url, gateway.connect().await)
        .await
        .unwrap();
    tokio::time::timeout(SOON, lease.wait_for(|status| status.held))
        .await
        .expect("the open socket takes the awake lease")
        .unwrap();
    assert_eq!(state.activity_lease.sockets(), 1);

    // The phone leaves. The gateway answers its close frame and drops the socket's lease in the
    // same step, so the answer (or the connection ending) means the tail has started.
    socket.close(None).await.unwrap();
    let answer = tokio::time::timeout(SOON, socket.next())
        .await
        .expect("the gateway notices the close at once, not at its next event");
    assert!(
        matches!(
            answer,
            None | Some(Ok(ClientMessage::Close(_))) | Some(Err(_))
        ),
        "{answer:?}"
    );
    let detached = Instant::now();
    assert_eq!(state.activity_lease.sockets(), 0);
    let tail_started = state.activity_lease.last_activity();

    // Only polls from here on, every 3 s through the tail.
    let history = "/api/v1/reference-chat/session-qa/history";
    while detached.elapsed() < HTTP_ACTIVITY_LEASE - Duration::from_secs(10) {
        gateway.request("GET", history, &token, None).await;
        let presence = serde_json::json!({ "visible": true });
        gateway
            .request(
                "POST",
                "/api/v1/push/panel-presence",
                &token,
                Some(presence),
            )
            .await;
        assert!(
            lease.borrow().held,
            "released {:?} after the close",
            detached.elapsed()
        );
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    assert_eq!(
        state.activity_lease.last_activity(),
        tail_started,
        "a poll moved the lease"
    );

    tokio::time::timeout(
        Duration::from_secs(20),
        lease.wait_for(|status| !status.held),
    )
    .await
    .expect("the lease ends once the tail has run")
    .unwrap();
    let held_for = detached.elapsed();
    assert!(
        held_for >= HTTP_ACTIVITY_LEASE && held_for < HTTP_ACTIVITY_LEASE + SOON,
        "released {held_for:?} after the close"
    );
}

/// Opens the events socket of the paired device `token`.
async fn open_events(
    gateway: &MemoryGateway,
    token: &str,
) -> tokio_tungstenite::WebSocketStream<DuplexStream> {
    let target = serde_json::json!({ "target": "/api/v1/events" });
    let (status, body) = gateway
        .request("POST", "/api/v1/socket-ticket", token, Some(target))
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let ticket: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let ticket = ticket["ticket"].as_str().expect("a socket ticket");
    let url = format!("ws://127.0.0.1/api/v1/events?ticket={ticket}");
    let (socket, _) = tokio_tungstenite::client_async(url, gateway.connect().await)
        .await
        .unwrap();
    socket
}

/// Every frame up to the `marker` event published after the ones under test.
async fn frames_until_marker(
    socket: &mut tokio_tungstenite::WebSocketStream<DuplexStream>,
) -> Vec<String> {
    let mut frames = Vec::new();
    loop {
        let message = tokio::time::timeout(SOON, socket.next())
            .await
            .expect("the marker arrives")
            .expect("the socket stays open")
            .unwrap();
        if let ClientMessage::Text(text) = message {
            if text.contains("marker") {
                return frames;
            }
            frames.push(text.to_string());
        }
    }
}

/// The paused clock only runs out once every task waits, so the gateway sent nothing.
async fn assert_silent(socket: &mut tokio_tungstenite::WebSocketStream<DuplexStream>) {
    let sent = tokio::time::timeout(SOON, socket.next()).await;
    assert!(sent.is_err(), "sent to a device with no grant: {sent:?}");
}

fn desktop_selection() -> crate::remote::protocol::RemoteActiveDesktopSelection {
    let tab = |id: &str, label: &str| crate::remote::protocol::RemoteTerminalTabInfo {
        id: id.into(),
        label: label.into(),
        session_id: Some(id.into()),
        ..Default::default()
    };
    let attention =
        |session: &str, workspace: &str| crate::remote::protocol::RemoteSessionAttention {
            backend_session_id: session.into(),
            workspace_id: workspace.into(),
            worktree_slug: None,
            state: "waiting".into(),
            agent_type: None,
        };
    crate::remote::protocol::RemoteActiveDesktopSelection {
        workspace_id: Some("secret-ws".into()),
        session_id: Some("session-hidden".into()),
        terminal_tabs: vec![
            tab("session-shared", "shared tab"),
            tab("session-hidden", "hidden tab"),
        ],
        session_attention: vec![
            attention("session-shared", "secret-ws"),
            attention("session-hidden", "secret-ws"),
        ],
        ..Default::default()
    }
}

/// A paired device is told only what its grant covers, in the snapshot and in later frames:
/// nothing before approval or after revocation, and only the granted session's tab with one.
#[tokio::test(start_paused = true)]
async fn the_events_socket_tells_a_device_only_what_its_grant_covers() {
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(crate::terminal::TerminalService::default()),
        crate::worktree::WorkspaceRegistry::new(),
    ));
    let pin = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "grant-phone")
        .unwrap();
    let gateway = MemoryGateway::start(Arc::clone(&state));
    // Names the granted session: a frame naming none is withheld from a narrow grant.
    let marker = r#"{"event":"marker","payload":{"sessionId":"session-shared"}}"#;
    let publish = || {
        state.set_active_selection(desktop_selection());
        state.emit_event(marker.into());
    };
    state.set_active_selection(desktop_selection());

    let mut never_approved = open_events(&gateway, &token).await;
    // Its subscription exists once the upgrade answered, so nothing published now is missed.
    publish();
    assert_silent(&mut never_approved).await;

    state
        .approve_device_grant(&device.id, Vec::new(), vec!["session-shared".into()])
        .unwrap();
    let mut granted = open_events(&gateway, &token).await;
    publish();
    let frames = frames_until_marker(&mut granted).await;
    assert_eq!(frames.len(), 2, "snapshot and change: {frames:?}");
    for frame in &frames {
        assert!(frame.contains("shared tab"), "{frame}");
        assert!(!frame.contains("hidden"), "{frame}");
    }

    assert!(state.revoke_device_grant(&device.id).unwrap());
    let mut revoked = open_events(&gateway, &token).await;
    publish();
    assert_silent(&mut revoked).await;
}

/// A frame that names no session speaks for the whole host. The owner's supervisor chat never
/// reaches a Mirror device, and any other host event only one whose grant holds nothing back.
#[tokio::test(start_paused = true)]
async fn a_mirror_device_is_not_sent_the_supervisor_chat_or_host_events_outside_its_grant() {
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(crate::terminal::TerminalService::default()),
        crate::worktree::WorkspaceRegistry::new(),
    ));
    let gateway = MemoryGateway::start(Arc::clone(&state));
    let pair = |name: &str, workspaces: Vec<String>, sessions: Vec<String>| {
        let pin = state
            .auth_manager
            .issue_mirror_test_grant(DevicePermission::Control);
        let (token, device) = state
            .auth_manager
            .exchange_pairing_code(&pin, name)
            .unwrap();
        state
            .approve_device_grant(&device.id, workspaces, sessions)
            .unwrap();
        token
    };
    let narrow = pair("narrow-phone", Vec::new(), vec!["session-shared".into()]);
    let full = pair("full-phone", vec!["*".into()], Vec::new());
    let mut narrow = open_events(&gateway, &narrow).await;
    let mut full = open_events(&gateway, &full).await;

    state.emit_desktop_event(
        ferryx_hub_proto::supervisor_chat::SUPERVISOR_CHAT_EVENT,
        serde_json::json!({ "kind": "turnUser", "content": "PROBE-SECRET" }),
    );
    state.emit_desktop_event("hostWideProbe", serde_json::json!({}));
    state.emit_desktop_event(
        "marker",
        serde_json::json!({ "sessionId": "session-shared" }),
    );

    let frames = frames_until_marker(&mut narrow).await;
    assert!(frames.is_empty(), "{frames:?}");
    let frames = frames_until_marker(&mut full).await;
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert!(frames[0].contains("hostWideProbe"), "{frames:?}");
}
