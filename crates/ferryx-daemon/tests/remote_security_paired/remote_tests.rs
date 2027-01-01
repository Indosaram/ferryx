use super::*;
use crate::remote::protocol::RemoteEventMessage;
use crate::remote::state::REMOTE_ACTIVE_SELECTION_CHANGED_EVENT;
use crate::terminal::{SessionAttachment, TerminalService};
use crate::worktree::WorktreeIdentity;
use std::path::PathBuf;
use std::sync::Arc;

#[path = "security_tests.rs"]
mod security;

#[path = "ssh_tests.rs"]
mod ssh;

#[path = "machine_auth_tests.rs"]
mod machine_auth;

/// Grants `device_id` the sessions of `workspace_id` (todo 9 per-device grant).
/// A `None` `sessions` grants every session in the workspace; a `Some` pins the
/// device to that subset. Under the retired single-desktop-selection lock a
/// paired device attached whatever the desktop focused; the grant model refuses
/// any attach outside the device's grant, so fixtures stage the grant they mean
/// to exercise.
fn grant_device(
    state: &RemoteGatewayState,
    device_id: &str,
    workspace_id: &str,
    sessions: Option<&[&str]>,
) {
    state
        .device_grants
        .grant(ferryx_remote_gateway::remote::device_grants::DeviceGrant {
            device_id: device_id.to_string(),
            allowed_workspaces: vec![workspace_id.to_string()],
            allowed_sessions: sessions.map(|ids| ids.iter().map(|id| id.to_string()).collect()),
            extra_sessions: Vec::new(),
            seeded: true,
            epoch: 0,
            ..Default::default()
        })
        .expect("grant device sessions");
}

#[test]
fn test_auth_manager_pairing_and_revocation() {
    let auth = AuthManager::new();
    let code = auth.issue_mirror_test_grant(DevicePermission::Control);

    // Invalid code fails
    assert!(auth
        .exchange_pairing_code("invalid_code", "test-device")
        .is_err());

    // Valid code succeeds
    let (token, device) = auth
        .exchange_pairing_code(&code, "test-device")
        .expect("exchange success");
    assert_eq!(device.permission, DevicePermission::Control);
    assert!(!device.revoked);

    // Code is single use
    assert!(auth.exchange_pairing_code(&code, "test-device-2").is_err());

    // Validate token
    let validated = auth.validate_token(&token).expect("validate success");
    assert_eq!(validated.id, device.id);

    // Revoke device: it is deleted outright, so its token is simply unknown.
    assert!(auth.revoke_device(&device.id).unwrap());
    assert!(auth.list_devices().is_empty());
    assert!(matches!(
        auth.validate_token(&token),
        Err(AuthError::Unauthorized)
    ));
}

#[test]
fn paired_outcome_wire_preserves_atomic_identity_and_unknown_generation() {
    let outcome = crate::remote::backend::RemotePairedRecoveryOutcome {
        backend_session_id: "paired-1".into(),
        daemon_epoch: "epoch-1".into(),
        incarnation: "incarnation-1".into(),
        generation: Some(u64::MAX),
        state: "blocked".into(),
        blocked_reason: Some("permission_denied".into()),
        exit_code: None,
    };
    let axum::extract::ws::Message::Text(text) =
        crate::remote::server::terminal_outcome_message("paired-1", outcome.clone())
    else {
        panic!("expected text");
    };
    let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(frame["target"]["daemonEpoch"], "epoch-1");
    assert_eq!(frame["target"]["backendSessionId"], "paired-1");
    assert_eq!(frame["incarnation"], "incarnation-1");
    assert_eq!(frame["generation"], u64::MAX.to_string());
    assert_eq!(frame["blockedReason"], "permission_denied");
    let mut unknown = outcome;
    unknown.generation = None;
    let axum::extract::ws::Message::Text(text) =
        crate::remote::server::terminal_outcome_message("paired-1", unknown)
    else {
        panic!("expected text");
    };
    let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(frame["generation"].is_null());
    assert!(frame["exitCode"].is_null());
}

#[tokio::test]
async fn test_active_selection_is_visible_to_a_receiver_that_subscribes_afterwards() {
    let terminal_service = Arc::new(TerminalService::default());
    let state = Arc::new(RemoteGatewayState::new(
        terminal_service,
        crate::worktree::WorkspaceRegistry::new(),
    ));

    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: None,
        worktree_slug: None,
        worktree_label: None,
        session_id: Some("session-late-subscriber".to_string()),
        ..Default::default()
    });

    let receiver = state.active_session_watch_rx();
    assert_eq!(
        receiver.borrow().as_deref(),
        Some("session-late-subscriber"),
        "a client attaching after the desktop selection was set must observe that selection"
    );

    state.clear_active_selection();
    assert_eq!(state.active_session_watch_rx().borrow().as_deref(), None);
}

#[tokio::test]
async fn test_remote_server_rejects_off_mode_without_binding() {
    let terminal_service = Arc::new(TerminalService::default());
    let state = Arc::new(RemoteGatewayState::new(
        terminal_service,
        crate::worktree::WorkspaceRegistry::new(),
    ));

    assert_eq!(state.config.read().mode, RemoteNetworkMode::Off);
    assert!(start_remote_server(Arc::clone(&state)).await.is_err());
    assert!(!*state.is_running.read());
    assert!(state.bound_address.read().is_none());
}

#[tokio::test]
async fn test_remote_server_health_and_lifecycle() {
    let terminal_service = Arc::new(TerminalService::default());
    let state = Arc::new(RemoteGatewayState::new(
        terminal_service,
        crate::worktree::WorkspaceRegistry::new(),
    ));

    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::Tailscale,
        port: 0, // OS assigns available port
        allow_control: true,
        relay_url: None,
    };

    let (handle, addr) =
        start_remote_server_with_resolver(Arc::clone(&state), Arc::new(LoopbackOverlayResolver))
            .await
            .expect("start server");
    assert!(addr.ip().is_unspecified() || addr.ip().is_loopback());

    // Health endpoint
    let client = reqwest_like_health(&format!("http://{addr}/api/v1/health")).await;
    assert!(client);

    handle.stop();
}

async fn reqwest_like_health(url: &str) -> bool {
    // simple TCP request
    let parsed: std::net::SocketAddr = url
        .trim_start_matches("http://")
        .trim_end_matches("/api/v1/health")
        .parse()
        .unwrap();
    if let Ok(mut stream) = tokio::net::TcpStream::connect(parsed).await {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let req = b"GET /api/v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(req).await;
        let mut buf = [0u8; 1024];
        if let Ok(n) = stream.read(&mut buf).await {
            let res = String::from_utf8_lossy(&buf[..n]);
            return res.contains("200 OK") && res.contains(r#""status":"ok""#);
        }
    }
    false
}

#[tokio::test]
async fn test_terminal_preferences_requires_a_valid_unrevoked_remote_token() {
    let terminal_service = Arc::new(TerminalService::default());
    let state = Arc::new(RemoteGatewayState::new(
        terminal_service,
        crate::worktree::WorkspaceRegistry::new(),
    ));
    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::LocalNetwork,
        port: 0,
        allow_control: true,
        relay_url: None,
    };
    let (handle, addr) = start_remote_server(Arc::clone(&state))
        .await
        .expect("start remote server");

    let (missing_status, _) =
        http_request(addr, "GET", "/api/v1/terminal/preferences", None, None).await;
    assert_eq!(missing_status, 401);

    let (invalid_status, _) = http_request(
        addr,
        "GET",
        "/api/v1/terminal/preferences",
        Some("not-a-valid-token"),
        None,
    )
    .await;
    assert_eq!(invalid_status, 401);

    let pairing_code = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&pairing_code, "PreferencesTest")
        .expect("pair test device");

    let (valid_status, _) = http_request(
        addr,
        "GET",
        "/api/v1/terminal/preferences",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(valid_status, 200);

    assert!(state.auth_manager.revoke_device(&device.id).unwrap());
    let (revoked_status, _) = http_request(
        addr,
        "GET",
        "/api/v1/terminal/preferences",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(revoked_status, 401);

    handle.stop();
}

#[tokio::test]
async fn test_active_selection_change_is_broadcast_to_authenticated_event_clients() {
    let terminal_service = Arc::new(TerminalService::default());
    let state = Arc::new(RemoteGatewayState::new(
        terminal_service,
        crate::worktree::WorkspaceRegistry::new(),
    ));
    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::LocalNetwork,
        port: 0,
        allow_control: true,
        relay_url: None,
    };
    let (handle, addr) = start_remote_server(Arc::clone(&state))
        .await
        .expect("start remote server");

    let pairing_code = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&pairing_code, "EventTest")
        .expect("pair event client");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant event client");
    let mut events_socket = open_ws_stream(addr, "/api/v1/events", Some(&token)).await;

    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("remote-e2e".into()),
        worktree_slug: Some("mobile-control".into()),
        worktree_label: Some("mobile-control".into()),
        session_id: Some("focused-session".into()),
        ..Default::default()
    });

    let message = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        read_server_ws_text_frame(&mut events_socket),
    )
    .await
    .expect("timed out waiting for active selection event");
    let event: RemoteEventMessage = serde_json::from_str(&message).expect("parse event message");
    assert_eq!(event.event, REMOTE_ACTIVE_SELECTION_CHANGED_EVENT);
    assert_eq!(event.payload["workspaceId"], "remote-e2e");
    assert_eq!(event.payload["worktreeSlug"], "mobile-control");
    assert_eq!(event.payload["sessionId"], "focused-session");

    handle.stop();
}

#[tokio::test]
async fn test_authenticated_event_clients_receive_the_current_active_selection_on_connect() {
    let terminal_service = Arc::new(TerminalService::default());
    let state = Arc::new(RemoteGatewayState::new(
        terminal_service,
        crate::worktree::WorkspaceRegistry::new(),
    ));
    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::LocalNetwork,
        port: 0,
        allow_control: true,
        relay_url: None,
    };
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("remote-e2e".into()),
        worktree_slug: Some("mobile-control".into()),
        worktree_label: Some("mobile-control".into()),
        session_id: Some("focused-session".into()),
        ..Default::default()
    });
    let (handle, addr) = start_remote_server(Arc::clone(&state))
        .await
        .expect("start remote server");

    let pairing_code = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&pairing_code, "LateEventClient")
        .expect("pair event client");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant event client");
    let mut events_socket = open_ws_stream(addr, "/api/v1/events", Some(&token)).await;

    let message = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        read_server_ws_text_frame(&mut events_socket),
    )
    .await
    .expect("timed out waiting for active selection snapshot");
    let event: RemoteEventMessage = serde_json::from_str(&message).expect("parse event message");
    assert_eq!(event.event, REMOTE_ACTIVE_SELECTION_CHANGED_EVENT);
    assert_eq!(event.payload["workspaceId"], "remote-e2e");
    assert_eq!(event.payload["worktreeSlug"], "mobile-control");
    assert_eq!(event.payload["sessionId"], "focused-session");

    handle.stop();
}

#[tokio::test]
async fn test_authenticated_event_clients_receive_selection_changes_after_the_snapshot() {
    let terminal_service = Arc::new(TerminalService::default());
    let state = Arc::new(RemoteGatewayState::new(
        terminal_service,
        crate::worktree::WorkspaceRegistry::new(),
    ));
    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::LocalNetwork,
        port: 0,
        allow_control: true,
        relay_url: None,
    };
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("first-workspace".into()),
        worktree_slug: Some("first-worktree".into()),
        worktree_label: Some("first-worktree".into()),
        session_id: Some("first-session".into()),
        ..Default::default()
    });
    let (handle, addr) = start_remote_server(Arc::clone(&state))
        .await
        .expect("start remote server");

    let pairing_code = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&pairing_code, "OrderedEventClient")
        .expect("pair event client");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant event client");
    let mut events_socket = open_ws_stream(addr, "/api/v1/events", Some(&token)).await;

    let snapshot = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        read_server_ws_text_frame(&mut events_socket),
    )
    .await
    .expect("timed out waiting for active selection snapshot");
    let snapshot: RemoteEventMessage = serde_json::from_str(&snapshot).expect("parse snapshot");
    assert_eq!(snapshot.event, REMOTE_ACTIVE_SELECTION_CHANGED_EVENT);
    assert_eq!(snapshot.payload["workspaceId"], "first-workspace");

    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("second-workspace".into()),
        worktree_slug: Some("second-worktree".into()),
        worktree_label: Some("second-worktree".into()),
        session_id: Some("second-session".into()),
        ..Default::default()
    });

    let update = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        read_server_ws_text_frame(&mut events_socket),
    )
    .await
    .expect("timed out waiting for active selection update");
    let update: RemoteEventMessage = serde_json::from_str(&update).expect("parse update");
    assert_eq!(update.event, REMOTE_ACTIVE_SELECTION_CHANGED_EVENT);
    assert_eq!(update.payload["workspaceId"], "second-workspace");
    assert_eq!(update.payload["worktreeSlug"], "second-worktree");
    assert_eq!(update.payload["sessionId"], "second-session");

    handle.stop();
}

#[tokio::test]
async fn remote_server_serves_no_web_page() {
    let terminal_service = Arc::new(TerminalService::default());
    let state = Arc::new(RemoteGatewayState::new(
        terminal_service,
        crate::worktree::WorkspaceRegistry::new(),
    ));

    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::LocalNetwork,
        port: 0,
        allow_control: true,
        relay_url: None,
    };

    let (handle, addr) = start_remote_server(Arc::clone(&state))
        .await
        .expect("start server");

    for path in ["/", "/login", "/pair", "/index.html", "/assets/index.js"] {
        let (status, body) = http_request(addr, "GET", path, None, None).await;
        assert_eq!(status, 404, "{path} answered {body}");
        assert!(body.contains("NOT_FOUND"), "{path} answered {body}");
    }

    handle.stop();
}

#[test]
fn test_derive_session_metadata_matches_workspace() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let repo_root = dir.path().join("repo");
    std::fs::create_dir_all(&repo_root).unwrap();
    crate::worktree::run_git(&repo_root, &["init"]).expect("git init");
    let wt = repo_root.join("wt-a");
    std::fs::create_dir_all(&wt).unwrap();

    let registry = crate::worktree::WorkspaceRegistry::new();
    registry.register("ws1", &repo_root).expect("register");
    let cache = crate::remote::server::WorkspaceSnapshotCache::build(&registry, None);

    // Path inside a registered workspace but not a listed git worktree (e.g. an
    // ad-hoc subdirectory terminal): workspace matches, label falls back to the
    // path relative to the workspace root.
    let (ws_id, label) = cache.derive_session_metadata(Some(&wt));
    assert_eq!(ws_id.as_deref(), Some("ws1"));
    assert_eq!(label.as_deref(), Some("wt-a"));

    // Nested ad-hoc subdirectory: label is the full relative path, not just the
    // leaf directory name, so it stays informative and collision-resistant.
    let nested = wt.join("src").join("feature");
    std::fs::create_dir_all(&nested).unwrap();
    let (ws_id, label) = cache.derive_session_metadata(Some(&nested));
    assert_eq!(ws_id.as_deref(), Some("ws1"));
    assert_eq!(label.as_deref(), Some("wt-a/src/feature"));

    // Path outside any registered workspace: no workspace id, best-effort label.
    let other = dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let (ws_id, label) = cache.derive_session_metadata(Some(&other));
    assert_eq!(ws_id, None);
    assert_eq!(label.as_deref(), Some("other"));

    // No owning worktree path at all.
    assert_eq!(cache.derive_session_metadata(None), (None, None));

    // The repo root itself (a session opened directly at the workspace root, not
    // in any subdirectory): must not panic, and should yield a sensible, non-empty
    // label. The root is git's "main" worktree entry, so it resolves via the
    // checked-out branch name rather than the relative-path fallback.
    let (ws_id, label) = cache.derive_session_metadata(Some(&repo_root));
    assert_eq!(ws_id.as_deref(), Some("ws1"));
    assert!(label.as_deref().is_some_and(|l| !l.is_empty()));

    // Nonexistent path (e.g. a worktree deleted after the session was spawned)
    // inside the registered root: canonicalize() fails and falls back to the raw
    // path without panicking.
    let missing = repo_root.join("does-not-exist");
    let (ws_id, label) = cache.derive_session_metadata(Some(&missing));
    assert_eq!(ws_id.as_deref(), Some("ws1"));
    assert_eq!(label.as_deref(), Some("does-not-exist"));
}

async fn http_request(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("tcp connect");
    let _ = stream.set_nodelay(true);
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    if let Some(b) = body {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
        req.push_str("\r\n");
        req.push_str(b);
    } else {
        req.push_str("\r\n");
    }
    stream.write_all(req.as_bytes()).await.expect("tcp write");
    let mut resp_buf = Vec::new();
    stream.read_to_end(&mut resp_buf).await.expect("tcp read");
    let resp_str = String::from_utf8_lossy(&resp_buf).into_owned();
    let status_code = resp_str
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let body = resp_str.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status_code, body)
}

async fn ws_handshake_status(addr: std::net::SocketAddr, path: &str, token: Option<&str>) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("tcp connect");
    let auth_header = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{auth_header}\r\n"
    );
    stream.write_all(req.as_bytes()).await.expect("tcp write");
    let mut buf = [0u8; 1024];
    let n = stream.read(&mut buf).await.expect("tcp read");
    let resp_str = String::from_utf8_lossy(&buf[..n]);
    resp_str
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0)
}

#[tokio::test]
async fn scoped_remote_inventory_lists_registered_projects_without_desktop() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let registry = crate::worktree::WorkspaceRegistry::new();
    let mut roots = Vec::new();
    for workspace_id in ["qa-one", "qa-two"] {
        let root = dir.path().join(workspace_id);
        std::fs::create_dir_all(&root).expect("fixture directory");
        crate::worktree::run_git(&root, &["init"]).expect("git init");
        crate::worktree::run_git(
            &root,
            &[
                "-c",
                "user.name=Ferryx QA",
                "-c",
                "user.email=qa@ferryx.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "fixture",
            ],
        )
        .expect("fixture commit");
        registry.register(workspace_id, &root).expect("register");
        roots.push((workspace_id, root));
    }

    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(crate::terminal::TerminalOutputHub::default());
    let terminal_service = Arc::new(TerminalService::new(Arc::clone(&pty), hub));
    let mut expected_ids = Vec::new();
    let mut receivers = Vec::new();
    for (workspace_id, root) in &roots {
        let manager = registry.manager(workspace_id).expect("manager");
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.cwd(root);
        let (id, receiver) = pty
            .spawn_in_worktree(command, 80, 24, &manager, root)
            .expect("isolated PTY");
        expected_ids.push(id);
        receivers.push(receiver);
    }
    let state = Arc::new(RemoteGatewayState::new(terminal_service, registry));
    assert!(state.active_selection().is_none());
    let code = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::View);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&code, "Inventory fixture")
        .expect("pair");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant fixture device");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("isolated listener");
    let addr = listener.local_addr().expect("listener address");
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, create_remote_router(state))
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
            .expect("server exit");
    });
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        http_request(addr, "GET", "/api/v1/sessions", Some(&token), None),
    )
    .await;

    // Teardown precedes assertions so a RED result leaves no PTY or listener.
    let _ = shutdown_tx.send(());
    server.await.expect("join server");
    for id in &expected_ids {
        pty.close_session(id).await.expect("close fixture PTY");
    }
    drop(receivers);

    let (status, body) = response.expect("bounded HTTP response");
    assert_eq!(status, 200);
    let sessions: Vec<RemoteTerminalSession> = serde_json::from_str(&body).expect("session DTOs");
    let mut actual_ids: Vec<_> = sessions
        .iter()
        .map(|session| session.session_id.clone())
        .collect();
    actual_ids.sort();
    expected_ids.sort();
    assert_eq!(
        actual_ids, expected_ids,
        "Authenticated remote inventory must list both registered projects without desktop selection"
    );
    let mut workspaces: Vec<_> = sessions
        .iter()
        .filter_map(|session| session.workspace_id.as_deref())
        .collect();
    workspaces.sort();
    assert_eq!(workspaces, vec!["qa-one", "qa-two"]);
    assert!(!body.contains(dir.path().to_str().expect("fixture path")));
}

#[tokio::test]
async fn test_active_desktop_terminal_contract_and_safe_selection_bridge() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let repo_root = dir.path().join("repo");
    std::fs::create_dir_all(&repo_root).unwrap();
    crate::worktree::run_git(&repo_root, &["init"]).expect("git init");
    crate::worktree::run_git(
        &repo_root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "initial",
        ],
    )
    .expect("git commit");

    let registry = crate::worktree::WorkspaceRegistry::new();
    registry.register("ws1", &repo_root).expect("register");

    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(crate::terminal::TerminalOutputHub::default());
    let terminal_service = Arc::new(crate::terminal::TerminalService::new(
        Arc::clone(&pty),
        Arc::clone(&hub),
    ));

    let (s1, mut rx1) = pty
        .spawn(portable_pty::CommandBuilder::new("/bin/sh"), 80, 24)
        .expect("spawn s1");
    hub.register_session(&s1);
    let s1_clone = s1.clone();
    let hub_clone = Arc::clone(&hub);
    tokio::spawn(async move {
        while let Some(chunk) = rx1.recv().await {
            hub_clone.publish(&s1_clone, chunk);
        }
    });

    let (s2, mut rx2) = pty
        .spawn(portable_pty::CommandBuilder::new("/bin/sh"), 80, 24)
        .expect("spawn s2");
    hub.register_session(&s2);
    let s2_clone = s2.clone();
    let hub_clone2 = Arc::clone(&hub);
    tokio::spawn(async move {
        while let Some(chunk) = rx2.recv().await {
            hub_clone2.publish(&s2_clone, chunk);
        }
    });

    let state = Arc::new(RemoteGatewayState::new(
        Arc::clone(&terminal_service),
        registry.clone(),
    ));

    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::LocalNetwork,
        port: 0,
        allow_control: true,
        relay_url: None,
    };

    let (handle, addr) = start_remote_server(Arc::clone(&state))
        .await
        .expect("start server");

    let code_ctrl = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token_ctrl, device_ctrl) = state
        .auth_manager
        .exchange_pairing_code(&code_ctrl, "ControlDevice")
        .expect("pair ctrl");
    state
        .approve_device_grant(&device_ctrl.id, Vec::new(), Vec::new())
        .expect("grant fixture device");

    let code_view = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::View);
    let (token_view, _) = state
        .auth_manager
        .exchange_pairing_code(&code_view, "ViewDevice")
        .expect("pair view");

    // Per-device grants (todo 9): the control device holds BOTH sessions (so the
    // listing shows both and it can attach s1), while a second device holds only
    // s1 so the attach gate refuses its s2 request (a session outside its grant).
    let code_narrow = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token_narrow, device_narrow) = state
        .auth_manager
        .exchange_pairing_code(&code_narrow, "NarrowDevice")
        .expect("pair narrow");
    grant_device(&state, &device_narrow.id, "ws1", Some(&[&s1]));

    // 1. Without active selection set:
    // GET /api/v1/sessions must still return ALL running daemon sessions: listing
    // is decoupled from desktop active selection, which only supplies label metadata.
    let (status, body) =
        http_request(addr, "GET", "/api/v1/sessions", Some(&token_ctrl), None).await;
    assert_eq!(status, 200);
    let sessions: Vec<RemoteTerminalSession> = serde_json::from_str(&body).expect("parse sessions");
    let mut listed_ids: Vec<_> = sessions.iter().map(|s| s.session_id.clone()).collect();
    listed_ids.sort();
    let mut expected_ids = vec![s1.clone(), s2.clone()];
    expected_ids.sort();
    assert_eq!(
        listed_ids, expected_ids,
        "Running daemon sessions must be listed regardless of active desktop selection, got: {:?}",
        sessions
    );

    // GET /api/v1/workspace/state must also list all running sessions
    let (status, body) = http_request(
        addr,
        "GET",
        "/api/v1/workspace/state",
        Some(&token_ctrl),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let ws_state: RemoteWorkspaceState = serde_json::from_str(&body).expect("parse ws state");
    let mut ws_listed_ids: Vec<_> = ws_state
        .sessions
        .iter()
        .map(|s| s.session_id.clone())
        .collect();
    ws_listed_ids.sort();
    assert_eq!(
        ws_listed_ids, expected_ids,
        "Workspace state must list all running sessions regardless of active desktop selection, got: {:?}",
        ws_state.sessions
    );

    // Attach to valid session without active selection (headless mode) must succeed (101)
    let ws_status =
        ws_handshake_status(addr, &format!("/api/v1/terminal/{s1}"), Some(&token_ctrl)).await;
    assert_eq!(
        ws_status, 101,
        "Attach to valid session without active selection in headless mode must succeed"
    );

    // Attach to missing session without active selection returns 403 Forbidden
    let ws_status_missing = ws_handshake_status(
        addr,
        "/api/v1/terminal/nonexistent-session",
        Some(&token_ctrl),
    )
    .await;
    assert_eq!(
        ws_status_missing, 403,
        "Attach to non-existent session without active selection must return 403 Forbidden"
    );

    // 2. Set active selection to s1 (safe IDs only)
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws1".into()),
        worktree_slug: None,
        worktree_label: Some("main".into()),
        session_id: Some(s1.clone()),
        ..Default::default()
    });

    // GET /api/v1/sessions must still return BOTH s1 and s2: setting active selection
    // only supplies extra label metadata for the matching session, it never filters
    // the other running sessions out of the list.
    let (status, body) =
        http_request(addr, "GET", "/api/v1/sessions", Some(&token_ctrl), None).await;
    assert_eq!(status, 200);
    let sessions: Vec<RemoteTerminalSession> = serde_json::from_str(&body).expect("parse sessions");
    let mut listed_ids: Vec<_> = sessions.iter().map(|s| s.session_id.clone()).collect();
    listed_ids.sort();
    assert_eq!(
        listed_ids, expected_ids,
        "Active selection must not filter the running session list, got: {:?}",
        sessions
    );
    let active_entry = sessions
        .iter()
        .find(|s| s.session_id == s1)
        .expect("active session listed");
    assert_eq!(active_entry.workspace_id.as_deref(), Some("ws1"));

    // GET /api/v1/workspace/state sessions must also still return BOTH s1 and s2
    let (status, body) = http_request(
        addr,
        "GET",
        "/api/v1/workspace/state",
        Some(&token_ctrl),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let ws_state: RemoteWorkspaceState = serde_json::from_str(&body).expect("parse ws state");
    let mut ws_listed_ids: Vec<_> = ws_state
        .sessions
        .iter()
        .map(|s| s.session_id.clone())
        .collect();
    ws_listed_ids.sort();
    assert_eq!(ws_listed_ids, expected_ids);

    // Attach to s2 with the device granted ONLY s1 MUST return 403 Forbidden even
    // though the PTY exists: s2 is neither the granted-and-declared active session,
    // so the admission gate refuses it (todo 9/10).
    let ws_status_s2 =
        ws_handshake_status(addr, &format!("/api/v1/terminal/{s2}"), Some(&token_narrow)).await;
    assert_eq!(
        ws_status_s2, 403,
        "Attach to a session outside the device's grant must return 403 Forbidden"
    );

    // Attach to s1 (granted session) succeeds (101 Switching Protocols)
    let ws_status_s1 =
        ws_handshake_status(addr, &format!("/api/v1/terminal/{s1}"), Some(&token_ctrl)).await;
    assert_eq!(
        ws_status_s1, 101,
        "Attach to the granted session s1 must succeed with 101 Switching Protocols"
    );

    // 3. Mobile selection request route
    let event_received = Arc::new(parking_lot::Mutex::new(None));
    let event_received_clone = Arc::clone(&event_received);
    state.set_desktop_event_sink(Arc::new(move |event, payload| {
        *event_received_clone.lock() = Some((event.to_string(), payload));
    }));

    // View device cannot select workspace -> 403 Forbidden
    let (status, _) = http_request(
        addr,
        "POST",
        "/api/v1/workspace/select",
        Some(&token_view),
        Some(r#"{"workspaceId":"ws1"}"#),
    )
    .await;
    assert_eq!(
        status, 403,
        "View-only device must be rejected with 403 Forbidden on workspace selection"
    );

    // Unregistered workspace -> 400 Bad Request
    let (status, _) = http_request(
        addr,
        "POST",
        "/api/v1/workspace/select",
        Some(&token_ctrl),
        Some(r#"{"workspaceId":"nonexistent-ws"}"#),
    )
    .await;
    assert_eq!(
        status, 400,
        "Unregistered workspace selection must return 400 Bad Request"
    );

    // Control device selects registered workspace -> 200 OK. The selection is
    // recorded as the REQUESTING DEVICE'S OWN focus (todo 11): no desktop event
    // is emitted, and the desktop's own selection is left untouched.
    let (status, body) = http_request(
        addr,
        "POST",
        "/api/v1/workspace/select",
        Some(&token_ctrl),
        Some(r#"{"workspaceId":"ws1"}"#),
    )
    .await;
    assert_eq!(status, 200);
    let payload: serde_json::Value = serde_json::from_str(&body).expect("parse select payload");
    assert_eq!(payload["workspaceId"], "ws1");
    // Verify NEVER a local absolute path, cwd, or repoRoot in the response payload.
    assert!(
        !body.contains(repo_root.to_str().unwrap()),
        "Selection payload must never expose repo root or local absolute paths"
    );
    // No desktop selection event: the phone never moves the desktop's focus.
    assert!(
        event_received.lock().is_none(),
        "remote selection must not emit a desktop focus event (todo 11, IS-4)"
    );
    // The device's own selection recorded the workspace focus.
    let own = state
        .device_selection(&device_ctrl.id)
        .expect("device selection recorded");
    assert_eq!(own.workspace_id.as_deref(), Some("ws1"));

    // Create a worktree to test worktree selection
    let mgr = registry.manager("ws1").unwrap();
    let wt_path = mgr.worktree_path_for("ws1", "feat").expect("wt path");
    let _wt = mgr
        .create_worktree(crate::worktree::CreateWorktreeOptions {
            ws_id: "ws1".into(),
            slug: "feat".into(),
            path: wt_path.clone(),
            base_ref: None,
        })
        .expect("create worktree");

    // Select valid worktree: recorded as the device's own focus, no desktop event.
    let (status, body) = http_request(
        addr,
        "POST",
        "/api/v1/workspace/select",
        Some(&token_ctrl),
        Some(r#"{"workspaceId":"ws1","worktreeSlug":"feat"}"#),
    )
    .await;
    assert_eq!(status, 200);
    let wt_payload: serde_json::Value = serde_json::from_str(&body).expect("parse wt payload");
    assert_eq!(wt_payload["workspaceId"], "ws1");
    assert_eq!(wt_payload["worktreeSlug"], "feat");
    assert_eq!(wt_payload["worktree"]["wsId"], "ws1");
    assert_eq!(wt_payload["worktree"]["slug"], "feat");
    assert!(
        !body.contains(wt_path.to_str().unwrap()),
        "Worktree selection payload must not leak local path"
    );
    assert!(
        event_received.lock().is_none(),
        "remote worktree selection must not emit a desktop focus event"
    );
    let own_wt = state
        .device_selection(&device_ctrl.id)
        .expect("device selection recorded");
    assert_eq!(own_wt.workspace_id.as_deref(), Some("ws1"));
    assert_eq!(own_wt.worktree_slug.as_deref(), Some("feat"));

    // Select invalid worktree slug -> 400 Bad Request
    let (status, _) = http_request(
        addr,
        "POST",
        "/api/v1/workspace/select",
        Some(&token_ctrl),
        Some(r#"{"workspaceId":"ws1","worktreeSlug":"nonexistent"}"#),
    )
    .await;
    assert_eq!(status, 400);

    // 4. Test active session termination: when the active session actually exits
    // (not merely deselected), it stops being listed, but the still-running
    // background session s2 remains listed.
    pty.close_session(&s1).await.unwrap();
    let (status, body) =
        http_request(addr, "GET", "/api/v1/sessions", Some(&token_ctrl), None).await;
    assert_eq!(status, 200);
    let sessions_after_close: Vec<RemoteTerminalSession> =
        serde_json::from_str(&body).expect("parse sessions");
    let ids_after_close: Vec<_> = sessions_after_close
        .iter()
        .map(|s| s.session_id.clone())
        .collect();
    assert_eq!(
        ids_after_close,
        vec![s2.clone()],
        "Terminated session must no longer be listed, but other running sessions remain"
    );

    handle.stop();
    pty.close_session(&s2).await.unwrap();
}

async fn setup_test_daemon_with_remote_paths(
    config_path: Option<PathBuf>,
    auth_path: Option<PathBuf>,
) -> (
    tempfile::TempDir,
    Arc<crate::daemon::client::DaemonClient>,
    Arc<crate::daemon::server::DaemonServer>,
    tokio::task::JoinHandle<()>,
) {
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
    let server = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
        config_path,
        auth_path,
    ));
    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let s = Arc::clone(&server_clone);
            tokio::spawn(async move {
                s.handle_client(stream).await;
            });
        }
    });
    let client = Arc::new(crate::daemon::client::DaemonClient::new_with_socket(
        socket_path,
    ));
    (dir, client, server, server_task)
}

#[tokio::test]
async fn test_daemon_pairing_and_revocation_authority() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let config_path = dir.path().join("remote-config.json");
    let auth_path = dir.path().join("remote-auth.json");

    let (_daemon_dir, daemon_client, server, server_task) =
        setup_test_daemon_with_remote_paths(Some(config_path), Some(auth_path)).await;

    // Configure daemon to listen on local network port 0
    daemon_client
        .remote_configure(RemoteGatewayConfig {
            mode: RemoteNetworkMode::LocalNetwork,
            port: 0,
            allow_control: true,
            relay_url: None,
        })
        .await
        .expect("configure daemon");

    let status = daemon_client.remote_get_status().await.expect("status");
    assert!(status.is_running);
    let bound_addr: std::net::SocketAddr = status.bound_address.unwrap().parse().unwrap();

    let code = server
        .remote_state()
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);

    // Exchange the grant on the daemon's HTTP listener
    let (pair_status, pair_body) = http_request(
        bound_addr,
        "POST",
        "/api/v1/pair/exchange",
        None,
        Some(&format!(r#"{{"code":"{code}","deviceName":"AuthDevice"}}"#)),
    )
    .await;
    assert_eq!(pair_status, 200);
    let pair_json: serde_json::Value = serde_json::from_str(&pair_body).expect("parse");
    let token = pair_json["token"].as_str().unwrap();
    let device_id = pair_json["device"]["id"].as_str().unwrap();

    // Verify authenticated request succeeds
    let (devices_status, _) =
        http_request(bound_addr, "GET", "/api/v1/devices", Some(token), None).await;
    assert_eq!(devices_status, 200);

    // List devices via daemon client
    let devices = daemon_client
        .remote_list_devices()
        .await
        .expect("list devices");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].id, device_id);
    assert!(!devices[0].revoked);

    // Revoke device via daemon authority
    daemon_client
        .remote_revoke_device(device_id)
        .await
        .expect("revoke device");

    // Verify subsequent authenticated requests on daemon HTTP listener are rejected with 401 Unauthorized
    let (revoked_status, _) =
        http_request(bound_addr, "GET", "/api/v1/devices", Some(token), None).await;
    assert_eq!(
        revoked_status, 401,
        "Revoked token must be rejected with 401"
    );

    // Verify WebSocket connection with revoked token is rejected
    let ws_status = ws_handshake_status(bound_addr, "/api/v1/events", Some(token)).await;
    assert_eq!(
        ws_status, 401,
        "WebSocket with revoked token must return 401"
    );

    server_task.abort();
}

#[tokio::test]
async fn test_successful_enable_restores_and_disable_remains_off() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let config_path = dir.path().join("remote-config.json");
    let auth_path = dir.path().join("remote-auth.json");

    // Phase 1: Server 1 enables Remote listener on port 0 and persists
    {
        let server1 = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
            Some(config_path.clone()),
            Some(auth_path.clone()),
        ));
        server1
            .handle_remote_configure(RemoteGatewayConfig {
                mode: RemoteNetworkMode::LocalNetwork,
                port: 0,
                allow_control: true,
                relay_url: None,
            })
            .await
            .expect("enable server 1");

        assert!(server1.remote_state().bound_address.read().is_some());
        assert_eq!(
            server1.remote_state().config.read().mode,
            RemoteNetworkMode::LocalNetwork
        );
    }

    // Phase 2: Server 2 reopens with persisted enabled config
    {
        let server2 = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
            Some(config_path.clone()),
            Some(auth_path.clone()),
        ));
        // Verify persisted config was loaded as LocalNetwork
        assert_eq!(
            server2.remote_state().config.read().mode,
            RemoteNetworkMode::LocalNetwork
        );
        // Initially unbound
        assert!(!*server2.remote_state().is_running.read());

        // Restore listener on startup
        let persisted_cfg = server2.remote_state().config.read().clone();
        server2
            .handle_remote_configure(persisted_cfg)
            .await
            .expect("restore listener on startup");

        assert!(*server2.remote_state().is_running.read());
        let bound_addr = server2.remote_state().bound_address.read().clone().unwrap();
        assert!(reqwest_like_health(&format!("http://{bound_addr}/api/v1/health")).await);

        // Explicitly disable
        server2
            .handle_remote_configure(RemoteGatewayConfig {
                mode: RemoteNetworkMode::Off,
                port: 0,
                allow_control: true,
                relay_url: None,
            })
            .await
            .expect("disable server 2");

        assert!(!*server2.remote_state().is_running.read());
        assert_eq!(
            server2.remote_state().config.read().mode,
            RemoteNetworkMode::Off
        );
    }

    // Phase 3: Server 3 reopens after explicit disable -> remains Off and does not restore listener
    {
        let server3 = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
            Some(config_path.clone()),
            Some(auth_path.clone()),
        ));
        assert_eq!(
            server3.remote_state().config.read().mode,
            RemoteNetworkMode::Off
        );
        assert!(!*server3.remote_state().is_running.read());
        assert!(server3.remote_state().bound_address.read().is_none());
    }
}

#[tokio::test]
async fn test_occupied_port_enable_does_not_persist_enabled_intent() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let config_path = dir.path().join("remote-config.json");
    let auth_path = dir.path().join("remote-auth.json");

    let server = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
        Some(config_path.clone()),
        Some(auth_path.clone()),
    ));

    // Bind a separate TCP listener on 0.0.0.0 to occupy a port
    let occupied_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind occupied port");
    let occupied_port = occupied_listener.local_addr().unwrap().port();

    // Given: server starts with default Off configuration
    assert_eq!(
        server.remote_state().config.read().mode,
        RemoteNetworkMode::Off
    );

    // When: attempting to enable on the occupied port
    let enable_result = server
        .configure_gateway(RemoteGatewayConfig {
            mode: RemoteNetworkMode::LocalNetwork,
            port: occupied_port,
            allow_control: true,
            relay_url: None,
        })
        .await;

    // Then: enable fails
    assert!(
        enable_result.is_err(),
        "Configuring on an occupied port must fail"
    );

    // In-memory config must not remain in enabled mode
    assert_eq!(
        server.remote_state().config.read().mode,
        RemoteNetworkMode::Off,
        "In-memory config must roll back to Off after failed enable"
    );
    assert!(!*server.remote_state().is_running.read());
    assert!(server.remote_state().bound_address.read().is_none());

    // Persisted config on disk must NOT contain enabled mode
    if config_path.exists() {
        let content = std::fs::read_to_string(&config_path).expect("read config file");
        let parsed: serde_json::Value =
            serde_json::from_str(&content).expect("parse persisted config");
        assert_eq!(
            parsed["mode"], "off",
            "Persisted config mode must remain 'off' when bind fails, but found: {content}"
        );
    }
}

async fn open_ws_stream(
    addr: std::net::SocketAddr,
    path: &str,
    token: Option<&str>,
) -> tokio::net::TcpStream {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("tcp connect");
    let auth_header = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{auth_header}\r\n"
    );
    stream.write_all(req.as_bytes()).await.expect("tcp write");

    let mut response = Vec::new();
    let mut byte = [0u8; 1];
    while !response.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).await.expect("tcp read");
        assert_ne!(
            n, 0,
            "WebSocket upgrade response ended before headers completed"
        );
        response.push(byte[0]);
        assert!(
            response.len() <= 16 * 1024,
            "WebSocket upgrade headers too large"
        );
    }
    let resp_str = String::from_utf8_lossy(&response);
    assert!(
        resp_str.contains("101 Switching Protocols"),
        "WebSocket upgrade must succeed, got:\n{resp_str}"
    );
    stream
}

async fn read_server_ws_text_frame(stream: &mut tokio::net::TcpStream) -> String {
    let ServerWebSocketFrame::Text(text) = read_server_ws_frame(stream).await else {
        panic!("expected first server frame to be Text");
    };
    text
}

enum ServerWebSocketFrame {
    Text(String),
    Binary(Vec<u8>),
    Close,
}

async fn read_server_ws_frame(stream: &mut tokio::net::TcpStream) -> ServerWebSocketFrame {
    use tokio::io::AsyncReadExt;

    let mut header = [0u8; 2];
    match stream.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return ServerWebSocketFrame::Close;
        }
        Err(e) => panic!("read websocket frame header: {e}"),
    }
    assert_eq!(
        header[1] & 0x80,
        0,
        "server websocket frames must be unmasked"
    );

    let payload_len = match header[1] & 0x7f {
        len @ 0..=125 => usize::from(len),
        126 => {
            let mut extended = [0u8; 2];
            stream
                .read_exact(&mut extended)
                .await
                .expect("read websocket 16-bit payload length");
            usize::from(u16::from_be_bytes(extended))
        }
        127 => {
            let mut extended = [0u8; 8];
            stream
                .read_exact(&mut extended)
                .await
                .expect("read websocket 64-bit payload length");
            usize::try_from(u64::from_be_bytes(extended)).expect("websocket frame fits usize")
        }
        _ => unreachable!(),
    };

    let mut payload = vec![0u8; payload_len];
    stream
        .read_exact(&mut payload)
        .await
        .expect("read websocket frame payload");

    match header[0] & 0x0f {
        0x01 => ServerWebSocketFrame::Text(
            String::from_utf8(payload).expect("websocket Text frame is utf-8"),
        ),
        0x02 => ServerWebSocketFrame::Binary(payload),
        0x08 => ServerWebSocketFrame::Close,
        opcode => panic!("unexpected server websocket opcode: {opcode}"),
    }
}

async fn write_client_ws_frame(stream: &mut tokio::net::TcpStream, opcode: u8, payload: &[u8]) {
    use tokio::io::AsyncWriteExt;

    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | opcode);
    match payload.len() {
        len @ 0..=125 => frame.push(0x80 | u8::try_from(len).expect("payload length fits u8")),
        len @ 126..=65_535 => {
            frame.push(0x80 | 126);
            frame.extend_from_slice(
                &u16::try_from(len)
                    .expect("payload length fits u16")
                    .to_be_bytes(),
            );
        }
        len => {
            frame.push(0x80 | 127);
            frame.extend_from_slice(
                &u64::try_from(len)
                    .expect("payload length fits u64")
                    .to_be_bytes(),
            );
        }
    }

    let mask = [0x41, 0x92, 0x37, 0xe5];
    frame.extend_from_slice(&mask);
    for (index, byte) in payload.iter().enumerate() {
        frame.push(byte ^ mask[index % mask.len()]);
    }
    stream
        .write_all(&frame)
        .await
        .expect("write masked websocket frame");
    let _ = stream.flush().await;
}

struct GridSocketTestHarness {
    pty: Arc<crate::terminal::PtyManager>,
    terminal_service: Arc<crate::terminal::TerminalService>,
    _state: Arc<RemoteGatewayState>,
    session_id: String,
    token: String,
    handle: RemoteServerHandle,
    addr: std::net::SocketAddr,
}

impl GridSocketTestHarness {
    async fn start(command: portable_pty::CommandBuilder, cols: u16, rows: u16) -> Self {
        let pty = Arc::new(crate::terminal::PtyManager::new());
        let hub = Arc::new(crate::terminal::TerminalOutputHub::default());
        let terminal_service = Arc::new(crate::terminal::TerminalService::new(
            Arc::clone(&pty),
            Arc::clone(&hub),
        ));
        let (session_id, mut pty_rx) = pty.spawn(command, cols, rows).expect("spawn test session");
        hub.register_session(&session_id);
        hub.record_initial_size(&session_id, cols, rows);
        let publish_session_id = session_id.clone();
        let publish_hub = Arc::clone(&hub);
        tokio::spawn(async move {
            while let Some(chunk) = pty_rx.recv().await {
                publish_hub.publish(&publish_session_id, chunk);
            }
        });

        let state = Arc::new(RemoteGatewayState::new(
            Arc::clone(&terminal_service),
            crate::worktree::WorkspaceRegistry::new(),
        ));
        *state.config.write() = RemoteGatewayConfig {
            mode: RemoteNetworkMode::LocalNetwork,
            port: 0,
            allow_control: true,
            relay_url: None,
        };
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws".to_string()),
            worktree_slug: None,
            worktree_label: None,
            session_id: Some(session_id.clone()),
            ..Default::default()
        });

        let pairing_code = state
            .auth_manager
            .issue_mirror_test_grant(DevicePermission::Control);
        let (token, device) = state
            .auth_manager
            .exchange_pairing_code(&pairing_code, "GridSocketTest")
            .expect("pair grid socket client");
        state
            .approve_device_grant(&device.id, Vec::new(), Vec::new())
            .expect("grant fixture device");
        let (handle, addr) = start_remote_server(Arc::clone(&state))
            .await
            .expect("start test server");

        Self {
            pty,
            terminal_service,
            _state: state,
            session_id,
            token,
            handle,
            addr,
        }
    }

    async fn stop(self) {
        self.handle.stop();
        self.pty
            .close_session(&self.session_id)
            .await
            .expect("cleanup test session");
    }
}

async fn open_grid_socket(harness: &GridSocketTestHarness) -> tokio::net::TcpStream {
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        open_ws_stream(
            harness.addr,
            &format!("/api/v1/terminal/{}?render=grid", harness.session_id),
            Some(&harness.token),
        ),
    )
    .await
    .expect("timed out opening grid websocket")
}

async fn read_grid_text_frame(stream: &mut tokio::net::TcpStream) -> serde_json::Value {
    let frame = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        read_server_ws_frame(stream),
    )
    .await
    .expect("timed out waiting for grid websocket frame");
    let ServerWebSocketFrame::Text(text) = frame else {
        panic!("grid socket must emit a Text frame");
    };
    serde_json::from_str(&text).expect("parse grid frame json")
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn test_grid_three_phone_sockets_busy_measurement() {
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.arg("-c");
    command.arg("sleep 60");
    let harness = GridSocketTestHarness::start(command, 80, 24).await;
    let mut readers = Vec::new();
    let counts: Vec<_> = (0..3)
        .map(|_| Arc::new(std::sync::atomic::AtomicUsize::new(0)))
        .collect();
    for count in &counts {
        let mut socket = open_grid_socket(&harness).await;
        assert_eq!(read_grid_text_frame(&mut socket).await["type"], "grid");
        let count = Arc::clone(count);
        readers.push(tokio::spawn(async move {
            loop {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    read_server_ws_frame(&mut socket),
                )
                .await
                {
                    Ok(ServerWebSocketFrame::Text(text)) => {
                        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                        assert!(matches!(frame["type"].as_str(), Some("grid" | "gridDiff")));
                        count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    _ => break,
                }
            }
        }));
    }
    let cpu_ticks = || {
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let fields: Vec<_> = stat
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .collect();
        fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
    };
    let mut payload = Vec::new();
    for row in 0..160 {
        payload.extend_from_slice(
            format!(
                "\x1b[{};1H\x1b[32m{row:04} busy terminal redraw {:064}\x1b[0m",
                row % 24 + 1,
                row
            )
            .as_bytes(),
        );
    }
    let hub = harness.terminal_service.output_hub();
    let mut ingest = Vec::new();
    let cpu_before = cpu_ticks();
    let start = std::time::Instant::now();
    for _ in 0..300 {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros() as u64;
        let published = hub
            .publish_with_read_timestamp(&harness.session_id, payload.clone(), Some(timestamp))
            .unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros() as u64;
        ingest.push(now - published.metrics_read_unix_micros.unwrap());
        tokio::time::sleep(std::time::Duration::from_millis(16)).await;
    }
    let cpu = cpu_ticks() - cpu_before;
    let elapsed = start.elapsed().as_secs_f64();
    ingest.sort_unstable();
    let p99 = ingest[ingest.len() * 99 / 100];
    let counts: Vec<_> = counts
        .iter()
        .map(|count| count.load(std::sync::atomic::Ordering::Relaxed))
        .collect();
    assert!(
        counts.iter().all(|count| *count >= 100),
        "every viewer must receive the busy stream: {counts:?}"
    );
    for reader in readers {
        reader.abort();
    }
    println!(
        "L24_MEASUREMENT {}",
        serde_json::json!({
            "viewers": 3, "samples": ingest.len(), "cpu_ticks": cpu,
            "elapsed_s": elapsed, "ingest_p99_us": p99,
            "payload_bytes": payload.len(), "ticks_per_second": cpu as f64 / elapsed,
            "frames_per_viewer": counts,
        })
    );
    harness.stop().await;
}

#[tokio::test]
async fn test_grid_render_attach_sends_full_frame_with_session_dimensions() {
    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(crate::terminal::TerminalOutputHub::default());
    let terminal_service = Arc::new(crate::terminal::TerminalService::new(
        Arc::clone(&pty),
        Arc::clone(&hub),
    ));

    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.arg("-c");
    command.arg("sleep 30");
    let (session_id, mut pty_rx) = pty
        .spawn(command, 93, 27)
        .expect("spawn grid mirror session");
    hub.register_session(&session_id);
    hub.record_initial_size(&session_id, 93, 27);
    let publish_session_id = session_id.clone();
    let publish_hub = Arc::clone(&hub);
    tokio::spawn(async move {
        while let Some(chunk) = pty_rx.recv().await {
            publish_hub.publish(&publish_session_id, chunk);
        }
    });

    let state = Arc::new(RemoteGatewayState::new(
        Arc::clone(&terminal_service),
        crate::worktree::WorkspaceRegistry::new(),
    ));
    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::LocalNetwork,
        port: 0,
        allow_control: true,
        relay_url: None,
    };
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws".to_string()),
        worktree_slug: None,
        worktree_label: None,
        session_id: Some(session_id.clone()),
        ..Default::default()
    });

    let pairing_code = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&pairing_code, "GridMirrorTest")
        .expect("pair grid client");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant fixture device");
    let (handle, addr) = start_remote_server(Arc::clone(&state))
        .await
        .expect("start grid remote server");

    let mut stream = open_ws_stream(
        addr,
        &format!("/api/v1/terminal/{session_id}?render=grid"),
        Some(&token),
    )
    .await;
    let text = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        read_server_ws_text_frame(&mut stream),
    )
    .await
    .expect("timed out waiting for initial grid Text frame");
    let frame: serde_json::Value = serde_json::from_str(&text).expect("parse grid frame json");
    assert_eq!(frame["type"], "grid");
    assert_eq!(frame["cols"], 93);
    assert_eq!(frame["rows"], 27);

    handle.stop();
    pty.close_session(&session_id)
        .await
        .expect("cleanup grid mirror session");
}

#[tokio::test]
async fn recovery_consistency_quiet_grid_socket_initial_snapshot() {
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.arg("-c");
    command.arg("IFS= read -r _");
    let harness = GridSocketTestHarness::start(command, 80, 24).await;

    let mut stream = open_grid_socket(&harness).await;
    let initial = read_grid_text_frame(&mut stream).await;
    assert_eq!(initial["type"], "grid");
    assert_eq!(initial["cols"], 80);
    assert_eq!(initial["rows"], 24);
    assert!(initial.get("lines").is_some());
    assert!(initial.get("cursor").is_some());

    harness.stop().await;
}

fn render_frame_text(frame: &serde_json::Value) -> String {
    frame["lines"]
        .as_array()
        .map(|lines| {
            lines
                .iter()
                .flat_map(|line| line["runs"].as_array().into_iter().flatten())
                .filter_map(|run| run["text"].as_str())
                .collect::<String>()
        })
        .unwrap_or_default()
}

async fn read_grid_text_until(
    stream: &mut tokio::net::TcpStream,
    marker: &str,
) -> serde_json::Value {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let frame = tokio::time::timeout_at(deadline, read_grid_text_frame(stream))
            .await
            .expect("timed out waiting for matching grid frame");
        if render_frame_text(&frame).contains(marker) {
            return frame;
        }
    }
}

#[tokio::test]
async fn recovery_consistency_grid_socket_replay_gap_recovers_retained_snapshot_prior_to_new_output(
) {
    let (tx, _) = tokio::sync::broadcast::channel(16);
    let session_id = "test-gap-retained-snapshot".to_string();
    let marker = "RETAINED_BEFORE_GAP";
    let backend = Arc::new(GapChunkTestBackend {
        session_id: session_id.clone(),
        tx: tx.clone(),
        snapshot_history: format!("{marker}\r\n").into_bytes(),
        snapshot_sequence: 10,
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        backend,
        crate::worktree::WorkspaceRegistry::new(),
    ));
    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::LocalNetwork,
        port: 0,
        allow_control: true,
        relay_url: None,
    };
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws".to_string()),
        session_id: Some(session_id.clone()),
        ..Default::default()
    });
    let pairing_code = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&pairing_code, "GridSocketTest")
        .expect("pair client");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant fixture device");
    let (handle, addr) = start_remote_server(state).await.expect("start server");
    let mut stream = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        open_ws_stream(
            addr,
            &format!("/api/v1/terminal/{session_id}?render=grid"),
            Some(&token),
        ),
    )
    .await
    .expect("timed out opening grid websocket");

    let initial = read_grid_text_frame(&mut stream).await;
    assert_eq!(initial["type"], "grid");
    assert_eq!(initial["cols"], 80);
    assert_eq!(initial["rows"], 24);
    assert!(render_frame_text(&initial).contains(marker));
    backend_test_send_gap(&tx, 11);

    // Observe that the gap immediately produces a full grid frame carrying the retained screen content,
    // PRIOR to any subsequent new output being published.
    let gap_frame = read_grid_text_frame(&mut stream).await;
    assert_eq!(
        gap_frame["type"], "grid",
        "gap recovery must emit a full grid frame"
    );
    assert_eq!(gap_frame["cols"], 80);
    assert_eq!(gap_frame["rows"], 24);
    let rendered = render_frame_text(&gap_frame);
    assert!(
        rendered.contains(marker),
        "gap recovery frame must preserve retained snapshot content prior to new output, got: {gap_frame}"
    );

    // Now publish subsequent new output after gap convergence.
    let post_marker = "AFTER_GAP_OUTPUT";
    backend_test_send_output(&tx, 12, format!("{post_marker}\\r\\n").into_bytes());

    let post_update = read_grid_text_until(&mut stream, post_marker).await;
    let post_rendered = render_frame_text(&post_update);
    assert!(
        post_rendered.contains(post_marker),
        "subsequent output must arrive after gap recovery, got: {post_update}"
    );

    handle.stop();
}

struct GapChunkTestBackend {
    session_id: String,
    tx: tokio::sync::broadcast::Sender<crate::terminal::output_hub::OutputChunk>,
    snapshot_history: Vec<u8>,
    snapshot_sequence: u64,
}

fn backend_test_send_gap(
    tx: &tokio::sync::broadcast::Sender<crate::terminal::output_hub::OutputChunk>,
    sequence: u64,
) {
    tx.send(crate::terminal::output_hub::OutputChunk {
        sequence,
        bytes: bytes::Bytes::new(),
        metrics_read_unix_micros: None,
        replay_gap: Some(crate::terminal::output_hub::ReplayGap {
            requested_after_sequence: sequence.saturating_sub(1),
            available_from_sequence: sequence,
        }),
    })
    .expect("grid websocket receiver must be subscribed before test event");
}

fn backend_test_send_output(
    tx: &tokio::sync::broadcast::Sender<crate::terminal::output_hub::OutputChunk>,
    sequence: u64,
    bytes: Vec<u8>,
) {
    tx.send(crate::terminal::output_hub::OutputChunk {
        sequence,
        bytes: bytes.into(),
        metrics_read_unix_micros: None,
        replay_gap: None,
    })
    .expect("grid websocket receiver must be subscribed before test event");
}

impl RemoteSessionBackend for GapChunkTestBackend {
    fn list_sessions(&self) -> futures_util::future::BoxFuture<'_, Vec<String>> {
        let id = self.session_id.clone();
        Box::pin(async move { vec![id] })
    }
    fn describe_session<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<RemoteSessionDetails, String>> {
        let id = self.session_id.clone();
        Box::pin(async move {
            Ok(RemoteSessionDetails {
                session_id: id,
                workspace_id: None,
                worktree_label: None,
                worktree_path: None,
                running: true,
                cols: 80,
                rows: 24,
                hub_owned: false,
            })
        })
    }
    fn attach_with_sequence<'a>(
        &'a self,
        _session_id: &'a str,
        _after_sequence: Option<u64>,
    ) -> futures_util::future::BoxFuture<'a, Result<SessionAttachment, String>> {
        let attachment = SessionAttachment {
            snapshot: crate::terminal::output_hub::AttachmentSnapshot {
                session_id: self.session_id.clone(),
                history_start_sequence: Some(1),
                history_end_sequence: Some(self.snapshot_sequence),
                history: self.snapshot_history.clone(),
                history_segments: Vec::new(),
                history_incomplete: false,
                gap: Some(crate::terminal::output_hub::ReplayGap {
                    requested_after_sequence: 1,
                    available_from_sequence: self.snapshot_sequence + 1,
                }),
            },
            receiver: self.tx.subscribe(),
        };
        Box::pin(async move { Ok(attachment) })
    }
    fn write_input<'a>(
        &'a self,
        _session_id: &'a str,
        _data: &'a [u8],
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn resize<'a>(
        &'a self,
        _session_id: &'a str,
        _cols: u16,
        _rows: u16,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn signal<'a>(
        &'a self,
        _session_id: &'a str,
        _signal: crate::terminal::TerminalSignal,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn recovery_consistency_grid_socket_non_empty_gap_chunk_covered_by_snapshot_does_not_duplicate(
) {
    let (tx, _rx) = tokio::sync::broadcast::channel(16);
    let session_id = "test-gap-non-empty-session".to_string();
    let backend = Arc::new(GapChunkTestBackend {
        session_id: session_id.clone(),
        tx: tx.clone(),
        snapshot_history: b"NON_DUPLICATE_TEXT\r\n".to_vec(),
        snapshot_sequence: 10,
    });

    let state = Arc::new(RemoteGatewayState::new_with_backend(
        backend,
        crate::worktree::WorkspaceRegistry::new(),
    ));
    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::LocalNetwork,
        port: 0,
        allow_control: true,
        relay_url: None,
    };
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws".to_string()),
        worktree_slug: None,
        worktree_label: None,
        session_id: Some(session_id.clone()),
        ..Default::default()
    });

    let pairing_code = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&pairing_code, "GridSocketTest")
        .expect("pair client");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant fixture device");
    let (handle, addr) = start_remote_server(Arc::clone(&state))
        .await
        .expect("start server");

    let mut stream = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        open_ws_stream(
            addr,
            &format!("/api/v1/terminal/{session_id}?render=grid"),
            Some(&token),
        ),
    )
    .await
    .expect("timed out opening websocket");

    let initial = read_grid_text_frame(&mut stream).await;
    assert_eq!(initial["type"], "grid");

    // Send a replay-gap chunk that has NON-EMPTY bytes and whose sequence (10)
    // is already covered by the snapshot's history_end_sequence (10).
    tx.send(crate::terminal::output_hub::OutputChunk {
        sequence: 10,
        bytes: bytes::Bytes::from_static(b"NON_DUPLICATE_TEXT\r\n"),
        metrics_read_unix_micros: None,
        replay_gap: Some(crate::terminal::output_hub::ReplayGap {
            requested_after_sequence: 1,
            available_from_sequence: 11,
        }),
    })
    .expect("send gap chunk with non-empty bytes");

    let gap_frame = read_grid_text_frame(&mut stream).await;
    assert_eq!(gap_frame["type"], "grid");
    let rendered = render_frame_text(&gap_frame);
    assert_eq!(
        rendered.matches("NON_DUPLICATE_TEXT").count(),
        1,
        "covered non-empty gap chunk bytes must not be duplicated: {rendered}"
    );

    handle.stop();
}

#[tokio::test]
async fn test_grid_render_initial_frame_uses_requested_viewport_dimensions() {
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.arg("-c");
    command.arg("sleep 30");
    let harness = GridSocketTestHarness::start(command, 93, 27).await;

    let mut stream = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        open_ws_stream(
            harness.addr,
            &format!(
                "/api/v1/terminal/{}?render=grid&cols=47&rows=18",
                harness.session_id
            ),
            Some(&harness.token),
        ),
    )
    .await
    .expect("timed out opening viewport-sized grid websocket");

    let initial = read_grid_text_frame(&mut stream).await;
    assert_eq!(initial["type"], "grid");
    assert_eq!(initial["cols"], 47);
    assert_eq!(initial["rows"], 18);
    let session = harness
        .terminal_service
        .get_session(&harness.session_id)
        .expect("active terminal session");
    assert_eq!(session.get_size(), (47, 18));

    harness.stop().await;
}

#[tokio::test]
async fn test_grid_render_live_pty_output_emits_grid_frame_after_attach() {
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.arg("-c");
    command.arg("IFS= read -r line; printf '%s\\n' \"$line\"; sleep 30");
    let harness = GridSocketTestHarness::start(command, 93, 27).await;
    let mut stream = open_grid_socket(&harness).await;

    let initial = read_grid_text_frame(&mut stream).await;
    assert_eq!(initial["type"], "grid");

    let marker = "FERRYX_GRID_LIVE_MARKER";
    harness
        .terminal_service
        .write_input(&harness.session_id, format!("{marker}\n").as_bytes())
        .expect("write test input to PTY");

    let update = read_grid_text_frame(&mut stream).await;
    assert!(
        matches!(update["type"].as_str(), Some("grid") | Some("gridDiff")),
        "live output must emit a grid or gridDiff frame, got: {update}"
    );
    let rendered = update["lines"]
        .as_array()
        .expect("grid frame includes lines")
        .iter()
        .flat_map(|line| line["runs"].as_array().into_iter().flatten())
        .filter_map(|run| run["text"].as_str())
        .collect::<String>();
    assert!(
        rendered.contains(marker),
        "live grid update must include PTY output marker, got: {update}"
    );

    harness.stop().await;
}

#[tokio::test]
async fn test_grid_render_resize_returns_full_frame_with_requested_geometry() {
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.arg("-c");
    command.arg("sleep 30");
    let harness = GridSocketTestHarness::start(command, 80, 24).await;
    let mut stream = open_grid_socket(&harness).await;

    let initial = read_grid_text_frame(&mut stream).await;
    assert_eq!(initial["type"], "grid");
    assert_eq!(initial["cols"], 80);
    assert_eq!(initial["rows"], 24);

    let resize = br#"{"type":"resize","cols":51,"rows":17}"#;
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        write_client_ws_frame(&mut stream, 0x01, resize),
    )
    .await
    .expect("timed out sending resize control frame");

    let resized = read_grid_text_frame(&mut stream).await;
    assert_eq!(
        resized["type"], "grid",
        "resize must return a full grid frame"
    );
    assert_eq!(resized["cols"], 51);
    assert_eq!(resized["rows"], 17);

    harness.stop().await;
}

#[tokio::test]
async fn test_legacy_terminal_socket_emits_binary_snapshot_without_grid_text_frames() {
    let marker = "FERRYX_LEGACY_BINARY_MARKER";
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.arg("-c");
    command.arg("IFS= read -r line; printf '%s\\n' \"$line\"; sleep 30");
    let harness = GridSocketTestHarness::start(command, 80, 24).await;

    let mut stream = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        open_ws_stream(
            harness.addr,
            &format!("/api/v1/terminal/{}", harness.session_id),
            Some(&harness.token),
        ),
    )
    .await
    .expect("timed out opening legacy websocket");
    harness
        .terminal_service
        .write_input(&harness.session_id, format!("{marker}\n").as_bytes())
        .expect("write test input to legacy PTY");
    let frame = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        read_server_ws_frame(&mut stream),
    )
    .await
    .expect("timed out waiting for legacy terminal output");

    let ServerWebSocketFrame::Binary(bytes) = frame else {
        panic!("legacy terminal socket must emit Binary, never a grid Text frame");
    };
    assert!(
        bytes
            .windows(marker.len())
            .any(|window| window == marker.as_bytes()),
        "legacy binary output frame must include the PTY output marker"
    );

    harness.stop().await;
}

#[tokio::test]
async fn test_connected_terminal_websocket_closed_when_own_device_selection_changes() {
    use tokio::io::AsyncReadExt;

    let dir = tempfile::TempDir::new().expect("tempdir");
    let repo_root = dir.path().join("repo");
    std::fs::create_dir_all(&repo_root).unwrap();
    crate::worktree::run_git(&repo_root, &["init"]).expect("git init");
    crate::worktree::run_git(
        &repo_root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "initial",
        ],
    )
    .expect("git commit");

    let registry = crate::worktree::WorkspaceRegistry::new();
    registry.register("ws1", &repo_root).expect("register");

    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(crate::terminal::TerminalOutputHub::default());
    let terminal_service = Arc::new(crate::terminal::TerminalService::new(
        Arc::clone(&pty),
        Arc::clone(&hub),
    ));

    let (s1, mut rx1) = pty
        .spawn(portable_pty::CommandBuilder::new("/bin/sh"), 80, 24)
        .expect("spawn s1");
    hub.register_session(&s1);
    let s1_clone = s1.clone();
    let hub_clone = Arc::clone(&hub);
    tokio::spawn(async move {
        while let Some(chunk) = rx1.recv().await {
            hub_clone.publish(&s1_clone, chunk);
        }
    });

    let (s2, mut rx2) = pty
        .spawn(portable_pty::CommandBuilder::new("/bin/sh"), 80, 24)
        .expect("spawn s2");
    hub.register_session(&s2);
    let s2_clone = s2.clone();
    let hub_clone2 = Arc::clone(&hub);
    tokio::spawn(async move {
        while let Some(chunk) = rx2.recv().await {
            hub_clone2.publish(&s2_clone, chunk);
        }
    });

    let state = Arc::new(RemoteGatewayState::new(
        Arc::clone(&terminal_service),
        registry.clone(),
    ));

    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::LocalNetwork,
        port: 0,
        allow_control: true,
        relay_url: None,
    };

    let (handle, addr) = start_remote_server(Arc::clone(&state))
        .await
        .expect("start server");

    let code_ctrl = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token_ctrl, device_ctrl) = state
        .auth_manager
        .exchange_pairing_code(&code_ctrl, "ControlDevice")
        .expect("pair ctrl");
    state
        .approve_device_grant(&device_ctrl.id, Vec::new(), Vec::new())
        .expect("grant fixture device");

    // 1. Declare the desktop selection as session s1 and give the device its own
    // matching selection (todo 11): the phone focuses s1 independently of the
    // desktop.
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws1".into()),
        worktree_slug: None,
        worktree_label: Some("main".into()),
        session_id: Some(s1.clone()),
        ..Default::default()
    });
    state.set_device_selection(
        &device_ctrl.id,
        &RemoteActiveDesktopSelection {
            workspace_id: Some("ws1".into()),
            worktree_slug: None,
            worktree_label: Some("main".into()),
            session_id: Some(s1.clone()),
            ..Default::default()
        },
    );

    // 2. Connect WebSocket to active session s1 -> succeeds
    let mut ws1_stream =
        open_ws_stream(addr, &format!("/api/v1/terminal/{s1}"), Some(&token_ctrl)).await;

    // 3. The desktop declaring s1 does not refuse s2: the device's grant alone decides.
    let s2_status =
        ws_handshake_status(addr, &format!("/api/v1/terminal/{s2}"), Some(&token_ctrl)).await;
    assert_eq!(s2_status, 101);

    // 4. The desktop moves focus from s1 to s2. Under the retired single-lock
    // model this closed the phone's socket; under per-device grants the phone
    // KEEPS its session: the desktop's focus is invariant from the device's.
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws1".into()),
        worktree_slug: None,
        worktree_label: Some("main".into()),
        session_id: Some(s2.clone()),
        ..Default::default()
    });

    // Bounded negative assertion: the socket must NOT close within the window.
    // Buffered PTY output is fine; a close/reset is not.
    let mut read_buf = [0u8; 1024];
    let desktop_move = tokio::time::timeout(std::time::Duration::from_millis(300), async {
        loop {
            match ws1_stream.read(&mut read_buf).await {
                Ok(0) => break "closed",
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
                    ) =>
                {
                    break "closed";
                }
                Err(error) => panic!("unexpected read error: {error}"),
            }
        }
    })
    .await;
    assert!(
        desktop_move.is_err(),
        "desktop focus change must not close the phone's socket (got {desktop_move:?})"
    );

    // 5. The phone's OWN selection moves to s2: only now does the socket bound
    // to s1 close (todo 11). This is the new invariant the watcher enforces.
    state.set_device_selection(
        &device_ctrl.id,
        &RemoteActiveDesktopSelection {
            workspace_id: Some("ws1".into()),
            worktree_slug: None,
            worktree_label: Some("main".into()),
            session_id: Some(s2.clone()),
            ..Default::default()
        },
    );
    let mut read_buf = [0u8; 1024];
    let close_result = tokio::time::timeout(std::time::Duration::from_millis(500), async {
        loop {
            match ws1_stream.read(&mut read_buf).await {
                Ok(0) => break,
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
                    ) =>
                {
                    break;
                }
                Err(error) => {
                    panic!("unexpected error waiting for focus-revoked socket close: {error}")
                }
            }
        }
    })
    .await;
    assert!(
        close_result.is_ok(),
        "WebSocket on s1 timed out waiting for the server to close it after the device's own selection moved to s2"
    );

    handle.stop();
    pty.close_session(&s1).await.unwrap();
    pty.close_session(&s2).await.unwrap();
}

#[tokio::test]
async fn test_daemon_owned_remote_chain_end_to_end() {
    // 1. Create test daemon with isolated paths
    let dir = tempfile::TempDir::new().expect("tempdir");
    let config_path = dir.path().join("remote-config.json");
    let auth_path = dir.path().join("remote-auth.json");
    let (_daemon_dir, daemon_client, server, server_task) =
        setup_test_daemon_with_remote_paths(Some(config_path), Some(auth_path)).await;

    // 2. Register temporary workspace repository
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    crate::worktree::run_git(&repo_dir, &["init"]).expect("git init");
    crate::worktree::run_git(
        &repo_dir,
        &[
            "-c",
            "user.name=Test User",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "initial commit",
        ],
    )
    .expect("git commit");

    let ws_id = "ws-e2e-chain";
    daemon_client
        .register_workspace(ws_id, repo_dir.to_str().unwrap())
        .await
        .expect("register workspace");

    // 3. Spawn real daemon PTY terminal
    let client_req_id = uuid::Uuid::new_v4().to_string();
    let session_id = daemon_client
        .spawn_terminal(
            client_req_id,
            ws_id.to_string(),
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: Some(repo_dir.to_str().unwrap().to_string()),
                cols: 80,
                rows: 24,
                shell: None,
            },
        )
        .await
        .expect("spawn daemon terminal");

    // 4. Publish backend session as active selection
    let active_selection = RemoteActiveDesktopSelection {
        workspace_id: Some(ws_id.to_string()),
        worktree_slug: None,
        worktree_label: Some("main".to_string()),
        session_id: Some(session_id.clone()),
        ..Default::default()
    };
    daemon_client
        .remote_set_active_selection(Some(active_selection))
        .await
        .expect("set active selection");

    // 5. Daemon-configure ephemeral Remote listener (port 0)
    daemon_client
        .remote_configure(RemoteGatewayConfig {
            mode: RemoteNetworkMode::LocalNetwork,
            port: 0,
            allow_control: true,
            relay_url: None,
        })
        .await
        .expect("configure remote listener");

    let status = daemon_client
        .remote_get_status()
        .await
        .expect("remote status");
    assert!(status.is_running);
    assert_eq!(status.mode, RemoteNetworkMode::LocalNetwork);
    let bound_addr: std::net::SocketAddr = status
        .bound_address
        .expect("bound address")
        .parse()
        .unwrap();

    // 6. Exchange a Control mirror grant
    let pair_code = server
        .remote_state()
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);

    let (pair_status, pair_body) = http_request(
        bound_addr,
        "POST",
        "/api/v1/pair/exchange",
        None,
        Some(&format!(
            r#"{{"code":"{pair_code}","deviceName":"E2EControlDevice"}}"#
        )),
    )
    .await;
    assert_eq!(pair_status, 200);
    let pair_parsed: serde_json::Value = serde_json::from_str(&pair_body).expect("parse pair resp");
    let token = pair_parsed["token"].as_str().expect("token").to_string();
    let pair_device_id = pair_parsed["device"]["id"]
        .as_str()
        .expect("device id")
        .to_string();
    // Per-device grant (todo 9): the control device may attach the focused session.
    server
        .remote_state()
        .device_grants
        .grant(ferryx_remote_gateway::remote::device_grants::DeviceGrant {
            device_id: pair_device_id.clone(),
            allowed_workspaces: vec![ws_id.to_string()],
            allowed_sessions: None,
            extra_sessions: Vec::new(),
            seeded: true,
            epoch: 0,
            ..Default::default()
        })
        .expect("grant control device workspace");

    // 7. Verify authenticated HTTP health & state exposes exactly that focused session
    let (health_status, health_body) =
        http_request(bound_addr, "GET", "/api/v1/health", None, None).await;
    assert_eq!(health_status, 200);
    assert!(health_body.contains(r#""status":"ok""#));

    let (sessions_status, sessions_body) =
        http_request(bound_addr, "GET", "/api/v1/sessions", Some(&token), None).await;
    assert_eq!(sessions_status, 200);
    let sessions: Vec<RemoteTerminalSession> =
        serde_json::from_str(&sessions_body).expect("parse sessions");
    assert_eq!(sessions.len(), 1, "Exactly one active session exposed");
    assert_eq!(sessions[0].session_id, session_id);
    assert_eq!(sessions[0].workspace_id.as_deref(), Some(ws_id));

    let (ws_state_status, ws_state_body) = http_request(
        bound_addr,
        "GET",
        "/api/v1/workspace/state",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(ws_state_status, 200);
    let ws_state: RemoteWorkspaceState =
        serde_json::from_str(&ws_state_body).expect("parse ws state");
    assert_eq!(ws_state.sessions.len(), 1);
    assert_eq!(ws_state.sessions[0].session_id, session_id);

    // 8. Perform authenticated terminal WebSocket handshake / attach
    let ws_status = ws_handshake_status(
        bound_addr,
        &format!("/api/v1/terminal/{session_id}"),
        Some(&token),
    )
    .await;
    assert_eq!(
        ws_status, 101,
        "WebSocket attach to active terminal must upgrade with 101"
    );

    // 9. Cleanly disable & abort test daemon
    daemon_client
        .remote_configure(RemoteGatewayConfig {
            mode: RemoteNetworkMode::Off,
            port: 0,
            allow_control: true,
            relay_url: None,
        })
        .await
        .expect("disable remote listener");

    let disabled_status = daemon_client
        .remote_get_status()
        .await
        .expect("disabled status");
    assert!(!disabled_status.is_running);
    assert_eq!(disabled_status.mode, RemoteNetworkMode::Off);

    daemon_client
        .close_terminal(&session_id)
        .await
        .expect("close terminal");

    server_task.abort();
}

/// F1 K3: a device paired after daemon start asks, the owner approves over the daemon
/// socket, sessions created later are covered, and revoking the grant refuses it again.
#[tokio::test]
async fn device_paired_after_start_is_approved_and_revoked_over_the_daemon_socket() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let (_daemon_dir, daemon_client, server, server_task) = setup_test_daemon_with_remote_paths(
        Some(dir.path().join("remote-config.json")),
        Some(dir.path().join("remote-auth.json")),
    )
    .await;
    let workspace = "ws-grant-lifecycle";
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).expect("create repo directory");
    crate::worktree::run_git(&repo, &["init"]).expect("git init");
    daemon_client
        .register_workspace(workspace, repo.to_str().expect("utf-8 path"))
        .await
        .expect("register workspace");
    daemon_client
        .remote_configure(RemoteGatewayConfig {
            mode: RemoteNetworkMode::LocalNetwork,
            port: 0,
            allow_control: true,
            relay_url: None,
        })
        .await
        .expect("configure remote listener");
    let addr: std::net::SocketAddr = daemon_client
        .remote_get_status()
        .await
        .expect("remote status")
        .bound_address
        .expect("bound address")
        .parse()
        .expect("parse bound address");
    let code = server
        .remote_state()
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token, device) = server
        .remote_state()
        .auth_manager
        .exchange_pairing_code(&code, "late-device")
        .expect("pair after start");

    let spawn_and_select = || async {
        let session_id = daemon_client
            .spawn_terminal(
                uuid::Uuid::new_v4().to_string(),
                workspace.to_string(),
                crate::daemon::session_service::SpawnOptions {
                    worktree: None,
                    cwd: Some(repo.to_str().expect("utf-8 path").to_string()),
                    cols: 80,
                    rows: 24,
                    shell: None,
                },
            )
            .await
            .expect("spawn daemon terminal");
        daemon_client
            .remote_set_active_selection(Some(RemoteActiveDesktopSelection {
                workspace_id: Some(workspace.to_string()),
                session_id: Some(session_id.clone()),
                ..Default::default()
            }))
            .await
            .expect("set active selection");
        session_id
    };
    let first = spawn_and_select().await;
    let attach = |session_id: String| {
        let token = token.clone();
        async move {
            let path = format!("/api/v1/terminal/{session_id}");
            ws_handshake_status(addr, &path, Some(&token)).await
        }
    };

    assert_eq!(attach(first.clone()).await, 403);
    let listed = daemon_client.remote_list_grants().await.expect("list");
    assert_eq!(listed.len(), 1);
    assert!(!listed[0].granted);
    assert_eq!(listed[0].requested_session_id.as_ref(), Some(&first));

    daemon_client
        .remote_approve_grant(&device.id, Vec::new(), Vec::new())
        .await
        .expect("approve");
    assert_eq!(attach(first.clone()).await, 101);
    let later = spawn_and_select().await;
    assert_eq!(
        attach(later.clone()).await,
        101,
        "a later session is covered"
    );

    let mut cut = server
        .remote_state()
        .auth_manager
        .device_revocation(&device.id)
        .expect("live socket signal");
    daemon_client
        .remote_revoke_grant(&device.id)
        .await
        .expect("revoke");
    assert!(*cut.borrow_and_update(), "live sockets are cut");
    assert_eq!(attach(later.clone()).await, 403);
    assert!(daemon_client.remote_revoke_grant(&device.id).await.is_err());
    assert!(daemon_client
        .remote_approve_grant("unknown-device", Vec::new(), Vec::new())
        .await
        .is_err());

    for session_id in [first, later] {
        daemon_client
            .close_terminal(&session_id)
            .await
            .expect("close terminal");
    }
    server_task.abort();
}

/// F1 N1: a paired Mirror device reads a pane's conversation and screen, and types into it,
/// only while its grant covers the pane. Never approved and revoked both refuse with the
/// terminal socket's typed codes.
#[tokio::test]
async fn reference_chat_is_refused_outside_the_device_grant() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let (_daemon_dir, daemon_client, server, server_task) = setup_test_daemon_with_remote_paths(
        Some(dir.path().join("remote-config.json")),
        Some(dir.path().join("remote-auth.json")),
    )
    .await;
    let workspace = "ws-chat-grant";
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).expect("create repo directory");
    crate::worktree::run_git(&repo, &["init"]).expect("git init");
    daemon_client
        .register_workspace(workspace, repo.to_str().expect("utf-8 path"))
        .await
        .expect("register workspace");
    daemon_client
        .remote_configure(RemoteGatewayConfig {
            mode: RemoteNetworkMode::LocalNetwork,
            port: 0,
            allow_control: true,
            relay_url: None,
        })
        .await
        .expect("configure remote listener");
    let addr: std::net::SocketAddr = daemon_client
        .remote_get_status()
        .await
        .expect("remote status")
        .bound_address
        .expect("bound address")
        .parse()
        .expect("parse bound address");
    let code = server
        .remote_state()
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token, device) = server
        .remote_state()
        .auth_manager
        .exchange_pairing_code(&code, "chat-device")
        .expect("pair after start");
    let session_id = daemon_client
        .spawn_terminal(
            uuid::Uuid::new_v4().to_string(),
            workspace.to_string(),
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: Some(repo.to_str().expect("utf-8 path").to_string()),
                cols: 80,
                rows: 24,
                shell: None,
            },
        )
        .await
        .expect("spawn daemon terminal");

    let identity = crate::remote::server::desktop_reference_chat_identity(&server.remote_state());
    let chat = format!("/api/v1/reference-chat/{session_id}");
    let query = format!(
        "hostId={}&ownerId={}&epoch={}&registryId=claude",
        identity.host_id, identity.owner_id, identity.epoch
    );
    let mutation = |params: serde_json::Value| {
        serde_json::json!({
            "requestId": uuid::Uuid::new_v4().to_string(),
            "target": {
                "hostId": identity.host_id,
                "ownerId": identity.owner_id,
                "epoch": identity.epoch,
                "backendSessionId": session_id,
            },
            "params": params,
        })
        .to_string()
    };
    let reads = [
        format!("{chat}/history?{query}"),
        format!("{chat}/screen?{query}"),
        format!("{chat}/prompt?{query}"),
        format!("{chat}/files?{query}"),
        format!("/api/v1/agent-history/{session_id}"),
    ];
    let writes = [
        (
            format!("{chat}/submit"),
            mutation(serde_json::json!({ "text": "echo leaked", "origin": "chat" })),
        ),
        (
            format!("{chat}/stop"),
            mutation(serde_json::json!({ "capability": "providerInterrupt" })),
        ),
    ];
    let assert_refused = |code: &'static str, action: &'static str| {
        let (reads, writes, token) = (&reads, &writes, &token);
        async move {
            let requests = reads
                .iter()
                .map(|path| ("GET", path, None))
                .chain(writes.iter().map(|(path, body)| ("POST", path, Some(body))));
            for (method, path, body) in requests {
                let (status, reply) =
                    http_request(addr, method, path, Some(token), body.map(String::as_str)).await;
                assert_eq!(status, 403, "{method} {path}: {reply}");
                assert!(reply.contains(code), "{method} {path}: {reply}");
                assert!(reply.contains(action), "{method} {path}: {reply}");
            }
        }
    };

    assert_refused("SESSION_NOT_GRANTED_TO_DEVICE", "approve").await;

    daemon_client
        .remote_approve_grant(&device.id, Vec::new(), Vec::new())
        .await
        .expect("approve");
    let (status, reply) = http_request(addr, "GET", &reads[1], Some(&token), None).await;
    assert_eq!(status, 200, "granted screen read: {reply}");
    let (status, reply) =
        http_request(addr, "POST", &writes[1].0, Some(&token), Some(&writes[1].1)).await;
    assert_eq!(status, 200, "granted stop: {reply}");

    daemon_client
        .remote_revoke_grant(&device.id)
        .await
        .expect("revoke");
    assert_refused("SESSION_NOT_GRANTED_TO_DEVICE", "approve").await;

    grant_device(
        &server.remote_state(),
        &device.id,
        "another-workspace",
        None,
    );
    assert_refused("SESSION_OUT_OF_DEVICE_SCOPE", "reselect").await;

    daemon_client
        .close_terminal(&session_id)
        .await
        .expect("close terminal");
    server_task.abort();
}

#[tokio::test]
async fn test_daemon_remote_worktree_selection_then_grid_terminal_control() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let config_path = dir.path().join("remote-config.json");
    let auth_path = dir.path().join("remote-auth.json");
    let (_daemon_dir, daemon_client, server, server_task) =
        setup_test_daemon_with_remote_paths(Some(config_path), Some(auth_path)).await;

    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir).expect("create repo directory");
    crate::worktree::run_git(&repo_dir, &["init"]).expect("git init");
    crate::worktree::run_git(
        &repo_dir,
        &[
            "-c",
            "user.name=Remote E2E",
            "-c",
            "user.email=remote-e2e@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "initial",
        ],
    )
    .expect("initial commit");

    let workspace_id = "remote-e2e";
    daemon_client
        .register_workspace(workspace_id, repo_dir.to_str().expect("repo path utf-8"))
        .await
        .expect("register workspace");
    let manager = server
        .workspace_registry()
        .manager(workspace_id)
        .expect("workspace manager");
    let worktree_slug = "mobile-control";

    daemon_client
        .remote_configure(RemoteGatewayConfig {
            mode: RemoteNetworkMode::LocalNetwork,
            port: 0,
            allow_control: true,
            relay_url: None,
        })
        .await
        .expect("configure remote listener");
    let bound_addr: std::net::SocketAddr = daemon_client
        .remote_get_status()
        .await
        .expect("remote status")
        .bound_address
        .expect("bound address")
        .parse()
        .expect("parse bound address");

    let machine_pair_code = server
        .remote_state()
        .auth_manager
        .issue_test_grant(
            DevicePermission::Control,
            crate::remote::auth::DeviceAccessScope::Machine,
        )
        .expect("issue a machine grant");
    let (machine_pair_status, machine_pair_body) = http_request(
        bound_addr,
        "POST",
        "/api/v1/pair/exchange",
        None,
        Some(&format!(
            r#"{{"code":"{machine_pair_code}","deviceName":"Remote E2E Machine"}}"#
        )),
    )
    .await;
    assert_eq!(machine_pair_status, 200);
    let machine_pair_response = serde_json::from_str::<serde_json::Value>(&machine_pair_body)
        .expect("machine pair response JSON");
    assert_eq!(
        machine_pair_response["device"]["accessScope"], "machine",
        "workspace projection uses an explicitly machine-scoped pairing"
    );
    let machine_token = machine_pair_response["token"]
        .as_str()
        .expect("machine pair token")
        .to_string();

    let mirror_pair_code = server
        .remote_state()
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (pair_status, pair_body) = http_request(
        bound_addr,
        "POST",
        "/api/v1/pair/exchange",
        None,
        Some(&format!(
            r#"{{"code":"{mirror_pair_code}","deviceName":"Remote E2E Mirror"}}"#
        )),
    )
    .await;
    assert_eq!(pair_status, 200);
    let pair_response: serde_json::Value =
        serde_json::from_str(&pair_body).expect("pair response JSON");
    let token = pair_response["token"]
        .as_str()
        .expect("pair token")
        .to_string();
    let mirror_device_id = pair_response["device"]["id"]
        .as_str()
        .expect("mirror device id")
        .to_string();
    // Per-device grant (todo 9): the mirror device may attach the worktree session.
    server
        .remote_state()
        .device_grants
        .grant(ferryx_remote_gateway::remote::device_grants::DeviceGrant {
            device_id: mirror_device_id.clone(),
            allowed_workspaces: vec![workspace_id.to_string()],
            allowed_sessions: None,
            extra_sessions: Vec::new(),
            seeded: true,
            epoch: 0,
            ..Default::default()
        })
        .expect("grant mirror device workspace");

    let create_body = format!(
        r#"{{"workspaceId":"{workspace_id}","worktree":{{"wsId":"{workspace_id}","slug":"{worktree_slug}"}},"baseRef":null}}"#
    );
    let (create_status, create_response) = http_request(
        bound_addr,
        "POST",
        "/api/v1/workspace/worktrees",
        Some(&token),
        Some(&create_body),
    )
    .await;
    assert_eq!(create_status, 200);
    let created: RemoteWorktreeInfo =
        serde_json::from_str(&create_response).expect("safe worktree response");
    assert_eq!(created.worktree_slug.as_deref(), Some(worktree_slug));
    assert!(
        !create_response.contains(dir.path().to_str().expect("temp root utf-8")),
        "worktree creation response must not expose local paths: {create_response}"
    );

    let worktree = manager
        .find_worktree_by_slug(workspace_id, worktree_slug)
        .expect("find managed worktree")
        .expect("created managed worktree");
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.arg("-c");
    command.arg("IFS= read -r line; printf '%s\\n' \"$line\"; sleep 30");
    let session_id = daemon_client
        .spawn_terminal(
            uuid::Uuid::new_v4().to_string(),
            workspace_id.to_string(),
            crate::daemon::session_service::SpawnOptions {
                worktree: Some(WorktreeIdentity {
                    ws_id: workspace_id.to_string(),
                    slug: worktree_slug.to_string(),
                }),
                cwd: Some(
                    worktree
                        .path
                        .to_str()
                        .expect("worktree path utf-8")
                        .to_string(),
                ),
                cols: 80,
                rows: 24,
                shell: None,
            },
        )
        .await
        .expect("spawn selected-worktree terminal");

    let (initial_status, initial_body) = http_request(
        bound_addr,
        "GET",
        "/api/v1/workspace/state",
        Some(&machine_token),
        None,
    )
    .await;
    assert_eq!(initial_status, 200);
    assert!(
        !initial_body.contains(dir.path().to_str().expect("temp root utf-8")),
        "remote state must not expose local paths: {initial_body}"
    );

    let select_body =
        format!(r#"{{"workspaceId":"{workspace_id}","worktreeSlug":"{worktree_slug}"}}"#);
    let (select_status, select_body_resp) = http_request(
        bound_addr,
        "POST",
        "/api/v1/workspace/select",
        Some(&token),
        Some(&select_body),
    )
    .await;
    assert_eq!(select_status, 200);
    // Per-device selection (todo 11, IS-4): the phone's selection is recorded as
    // ITS OWN focus and never emitted as a desktop focus event. The desktop's
    // own selection is unchanged by the phone.
    let selection_event: serde_json::Value =
        serde_json::from_str(&select_body_resp).expect("parse select response");
    assert_eq!(selection_event["workspaceId"], workspace_id);
    assert_eq!(selection_event["worktreeSlug"], worktree_slug);
    assert!(
        !selection_event
            .to_string()
            .contains(dir.path().to_str().expect("temp root utf-8")),
        "selection response must not expose local paths"
    );
    let own_selection = server
        .remote_state()
        .device_selection(&mirror_device_id)
        .expect("phone selection recorded as its own focus");
    assert_eq!(own_selection.workspace_id.as_deref(), Some(workspace_id));
    assert_eq!(own_selection.worktree_slug.as_deref(), Some(worktree_slug));

    daemon_client
        .remote_set_active_selection(Some(RemoteActiveDesktopSelection {
            workspace_id: Some(workspace_id.to_string()),
            worktree_slug: Some(worktree_slug.to_string()),
            worktree_label: worktree.branch_short_name().map(str::to_string),
            session_id: Some(session_id.clone()),
            ..Default::default()
        }))
        .await
        .expect("desktop confirms active selection");

    let (state_status, state_body) = http_request(
        bound_addr,
        "GET",
        "/api/v1/workspace/state",
        Some(&machine_token),
        None,
    )
    .await;
    assert_eq!(state_status, 200);
    let state: RemoteWorkspaceState = serde_json::from_str(&state_body).expect("workspace state");
    assert_eq!(state.active_workspace_id, workspace_id);
    assert_eq!(
        state.active_context.workspace_id.as_deref(),
        Some(workspace_id)
    );
    assert_eq!(
        state.active_context.worktree_slug.as_deref(),
        Some(worktree_slug)
    );
    assert!(
        state
            .projects
            .iter()
            .find(|project| project.workspace_id == workspace_id)
            .is_some_and(|project| {
                project
                    .worktrees
                    .iter()
                    .any(|worktree| worktree.worktree_slug.as_deref() == Some(worktree_slug))
            }),
        "remote state must expose the safe selected worktree option"
    );
    assert!(
        !state_body.contains(dir.path().to_str().expect("temp root utf-8")),
        "confirmed remote state must not expose local paths: {state_body}"
    );
    assert_eq!(state.sessions.len(), 1);
    assert_eq!(state.sessions[0].session_id, session_id);

    let mut socket = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        open_ws_stream(
            bound_addr,
            &format!("/api/v1/terminal/{session_id}?render=grid"),
            Some(&token),
        ),
    )
    .await
    .expect("timed out opening grid websocket");
    let initial_grid = read_grid_text_frame(&mut socket).await;
    assert_eq!(initial_grid["type"], "grid");

    let marker = "REMOTE_WORKTREE_TERMINAL_CONTROL_OK";
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        write_client_ws_frame(&mut socket, 0x02, format!("{marker}\n").as_bytes()),
    )
    .await
    .expect("timed out writing terminal control frame");
    let update = read_grid_text_frame(&mut socket).await;
    assert!(
        matches!(update["type"].as_str(), Some("grid") | Some("gridDiff")),
        "terminal output must return a grid frame: {update}"
    );
    let rendered = update["lines"]
        .as_array()
        .expect("grid lines")
        .iter()
        .flat_map(|line| line["runs"].as_array().into_iter().flatten())
        .filter_map(|run| run["text"].as_str())
        .collect::<String>();
    assert!(
        rendered.contains(marker),
        "grid response must contain terminal control marker: {update}"
    );

    daemon_client
        .remote_configure(RemoteGatewayConfig {
            mode: RemoteNetworkMode::Off,
            port: 0,
            allow_control: true,
            relay_url: None,
        })
        .await
        .expect("disable remote listener");
    daemon_client
        .close_terminal(&session_id)
        .await
        .expect("close terminal");
    server_task.abort();
}

/// A viewer that lagged while the ring still holds everything it missed is continued, not cleared.
#[tokio::test]
async fn test_legacy_terminal_socket_lag_without_a_gap_does_not_reset_the_viewer() {
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.arg("-c");
    command.arg("sleep 30");
    let harness = GridSocketTestHarness::start(command, 80, 24).await;
    let bound = std::time::Duration::from_secs(5);
    let hub = harness.terminal_service.output_hub();
    hub.publish(&harness.session_id, b"BEFORE".to_vec())
        .expect("publish history");
    let path = format!("/api/v1/terminal/{}", harness.session_id);
    let mut stream = tokio::time::timeout(
        bound,
        open_ws_stream(harness.addr, &path, Some(&harness.token)),
    )
    .await
    .expect("timed out opening legacy websocket");

    // No await between publishes on this single-threaded runtime, so the socket's receiver lags.
    for index in 0..200 {
        hub.publish(
            &harness.session_id,
            format!("chunk-{index:04};").into_bytes(),
        )
        .expect("publish output");
    }
    let mut received = Vec::new();
    while !received.ends_with(b"chunk-0199;") {
        let frame = tokio::time::timeout(bound, read_server_ws_frame(&mut stream))
            .await
            .expect("timed out waiting for the caught-up output");
        let ServerWebSocketFrame::Binary(bytes) = frame else {
            panic!("legacy terminal socket must emit Binary");
        };
        let metadata_end = bytes
            .iter()
            .position(|byte| *byte == 0x07)
            .expect("metadata");
        received.extend_from_slice(&bytes[metadata_end + 1..]);
    }
    let expected: String = (0..200).map(|index| format!("chunk-{index:04};")).collect();
    assert_eq!(received, format!("BEFORE{expected}").into_bytes());

    harness.stop().await;
}

#[tokio::test]
async fn test_remote_terminal_forced_lag_replays_with_explicit_gap_and_sequence_metadata() {
    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(crate::terminal::TerminalOutputHub::new(64));
    let terminal_service =
        crate::terminal::TerminalService::new(Arc::clone(&pty), Arc::clone(&hub));

    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.arg("-c");
    command.arg("sleep 30");
    let (session_id, _pty_rx) = pty
        .spawn(command, 80, 24)
        .expect("spawn forced-lag session");
    hub.register_session(&session_id);

    let mut initial = terminal_service
        .attach_with_sequence(&session_id, None)
        .expect("initial sequenced attach");

    for index in 0..1_100u64 {
        hub.publish(&session_id, format!("chunk-{index:04};").into_bytes())
            .expect("publish output");
    }

    let lag = initial.receiver.recv().await;
    assert!(matches!(
        lag,
        Err(tokio::sync::broadcast::error::RecvError::Lagged(_))
    ));

    let backend: Arc<dyn crate::remote::backend::RemoteSessionBackend> = Arc::new(terminal_service);
    let recovered =
        crate::remote::server::recover_remote_terminal_attachment(&backend, &session_id, None)
            .await
            .expect("remote lag recovery reattach");
    let gap = recovered
        .snapshot
        .gap
        .as_ref()
        .expect("eviction must report gap");
    assert_eq!(gap.requested_after_sequence, 0);
    assert!(gap.available_from_sequence > 1);
    assert!(recovered.snapshot.history_start_sequence.is_some());
    assert!(recovered.snapshot.history_end_sequence.is_some());
    assert!(!recovered.snapshot.history.is_empty());

    let frame =
        crate::remote::server::encode_remote_terminal_snapshot_frame(&recovered.snapshot, true);
    let prefix = b"\x1b]777;ferryx;";
    assert!(frame.starts_with(prefix));
    let metadata_end = frame[prefix.len()..]
        .iter()
        .position(|byte| *byte == 0x07)
        .map(|offset| prefix.len() + offset)
        .expect("OSC metadata terminator");
    let metadata: crate::remote::server::RemoteTerminalFrameMetadata =
        serde_json::from_slice(&frame[prefix.len()..metadata_end]).expect("frame metadata json");
    assert_eq!(metadata.kind, "replayGap");
    assert_eq!(metadata.requested_after_sequence.as_deref(), Some("0"));
    let expected_available = gap.available_from_sequence.to_string();
    assert_eq!(
        metadata.available_from_sequence.as_deref(),
        Some(expected_available.as_str())
    );
    let expected_end = recovered
        .snapshot
        .history_end_sequence
        .map(|sequence| sequence.to_string());
    assert_eq!(metadata.end_sequence.as_deref(), expected_end.as_deref());

    let frame_payload = &frame[metadata_end + 1..];
    assert!(frame_payload.starts_with(b"\x1bc"));
    assert_eq!(&frame_payload[2..], recovered.snapshot.history.as_slice());

    let live = hub
        .publish(&session_id, b"live-after-gap".to_vec())
        .expect("publish live output");
    let live_frame = crate::remote::server::encode_remote_terminal_output_frame(&live);
    let live_metadata_end = live_frame[prefix.len()..]
        .iter()
        .position(|byte| *byte == 0x07)
        .map(|offset| prefix.len() + offset)
        .expect("live metadata terminator");
    let live_metadata: crate::remote::server::RemoteTerminalFrameMetadata =
        serde_json::from_slice(&live_frame[prefix.len()..live_metadata_end])
            .expect("live frame metadata json");
    assert_eq!(live_metadata.kind, "output");
    let expected_live_sequence = live.sequence.to_string();
    assert_eq!(
        live_metadata.sequence.as_deref(),
        Some(expected_live_sequence.as_str())
    );
    assert_eq!(&live_frame[live_metadata_end + 1..], b"live-after-gap");

    pty.close_session(&session_id)
        .await
        .expect("cleanup forced-lag session");
}

#[tokio::test]
async fn test_remote_active_selection_safe_tab_descriptors_and_no_path_leakage() {
    use crate::remote::protocol::RemoteTerminalTabInfo;

    let tab1 = RemoteTerminalTabInfo {
        id: "tab-term-1".to_string(),
        label: "build".to_string(),
        session_id: Some("session-123".to_string()),
        ..Default::default()
    };
    let tab2 = RemoteTerminalTabInfo {
        id: "tab-term-2".to_string(),
        label: "tests".to_string(),
        session_id: Some("session-456".to_string()),
        ..Default::default()
    };

    let selection = RemoteActiveDesktopSelection {
        attention_inventory: Vec::new(),
        session_attention: Vec::new(),
        workspace_id: Some("proj-1".to_string()),
        worktree_slug: Some("feat".to_string()),
        worktree_label: Some("feature-cool".to_string()),
        session_id: Some("session-123".to_string()),
        tab_id: Some("tab-term-1".to_string()),
        terminal_tabs: vec![tab1.clone(), tab2.clone()],
    };

    let json_str = serde_json::to_string(&selection).expect("serialize selection");
    assert!(json_str.contains("\"tabId\":\"tab-term-1\""));
    assert!(json_str.contains("\"terminalTabs\":["));
    assert!(json_str.contains("\"id\":\"tab-term-1\""));
    assert!(json_str.contains("\"label\":\"build\""));
    assert!(json_str.contains("\"sessionId\":\"session-123\""));
    assert!(json_str.contains("\"id\":\"tab-term-2\""));
    assert!(json_str.contains("\"label\":\"tests\""));
    assert!(json_str.contains("\"sessionId\":\"session-456\""));

    // Ensure NO path leakage in serialized structure
    assert!(!json_str.contains("/Users/"));
    assert!(!json_str.contains("cwd"));
    assert!(!json_str.contains("worktreePath"));
    assert!(!json_str.contains("repoRoot"));

    // Deserialization with aliases (e.g. activeTabId, tabs, tabLabel)
    let aliased_json = serde_json::json!({
        "workspaceId": "proj-1",
        "activeTabId": "tab-term-2",
        "tabs": [
            { "tabId": "tab-term-2", "tabLabel": "tests" }
        ]
    });
    let parsed: RemoteActiveDesktopSelection =
        serde_json::from_value(aliased_json).expect("deserialize aliased selection");
    assert_eq!(parsed.tab_id.as_deref(), Some("tab-term-2"));
    assert_eq!(parsed.terminal_tabs.len(), 1);
    assert_eq!(parsed.terminal_tabs[0].id, "tab-term-2");
    assert_eq!(parsed.terminal_tabs[0].label, "tests");
}

#[tokio::test]
async fn test_remote_select_workspace_with_tab_selector_and_primary_worktree() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let repo_root = dir.path().join("repo");
    std::fs::create_dir_all(&repo_root).unwrap();
    crate::worktree::run_git(&repo_root, &["init"]).expect("git init");
    crate::worktree::run_git(
        &repo_root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "initial",
        ],
    )
    .expect("git commit");

    let registry = crate::worktree::WorkspaceRegistry::new();
    let workspace_id = "proj-safe";
    registry
        .register(workspace_id, &repo_root)
        .expect("register");
    let manager = registry.manager(workspace_id).expect("manager");

    let ident = WorktreeIdentity {
        ws_id: workspace_id.to_string(),
        slug: "feature-tab".to_string(),
    };
    let wt_path = manager
        .worktree_path_for(&ident.ws_id, &ident.slug)
        .expect("wt path");
    manager
        .create_worktree(crate::worktree::CreateWorktreeOptions::new(
            &ident.ws_id,
            &ident.slug,
            &wt_path,
        ))
        .expect("create worktree");

    let terminal_service = Arc::new(TerminalService::default());
    let state = Arc::new(RemoteGatewayState::new(terminal_service, registry));
    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::LocalNetwork,
        port: 0,
        allow_control: true,
        relay_url: None,
    };
    let (_handle, addr) = start_remote_server(Arc::clone(&state))
        .await
        .expect("start server");

    let code_ctrl = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token_ctrl, device_ctrl) = state
        .auth_manager
        .exchange_pairing_code(&code_ctrl, "ControlDevice")
        .expect("pair ctrl");
    state
        .approve_device_grant(&device_ctrl.id, Vec::new(), Vec::new())
        .expect("grant fixture device");

    let code_view = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::View);
    let (token_view, device_view) = state
        .auth_manager
        .exchange_pairing_code(&code_view, "ViewDevice")
        .expect("pair view");
    state
        .approve_device_grant(&device_view.id, Vec::new(), Vec::new())
        .expect("grant fixture device");

    let event_received = Arc::new(parking_lot::Mutex::new(None));
    let event_received_clone = Arc::clone(&event_received);
    state.set_desktop_event_sink(Arc::new(move |event, payload| {
        *event_received_clone.lock() = Some((event.to_string(), payload));
    }));

    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some(workspace_id.to_string()),
        worktree_slug: Some("feature-tab".to_string()),
        worktree_label: Some("feature-tab".to_string()),
        session_id: None,
        attention_inventory: Vec::new(),
        session_attention: Vec::new(),
        tab_id: Some("tab-term-selected".to_string()),
        terminal_tabs: vec![crate::remote::protocol::RemoteTerminalTabInfo {
            id: "tab-term-selected".to_string(),
            label: "Terminal 1".to_string(),
            ..Default::default()
        }],
    });

    // 1. View-only token must be rejected with 403 Forbidden
    let (status, _) = http_request(
        addr,
        "POST",
        "/api/v1/workspace/select",
        Some(&token_view),
        Some(
            &serde_json::json!({
                "workspaceId": workspace_id,
                "worktreeSlug": "feature-tab",
                "tabId": "tab-view-attempt"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, 403);

    let (status, _) = http_request(
        addr,
        "POST",
        "/api/v1/workspace/select",
        Some(&token_ctrl),
        Some(
            &serde_json::json!({
                "workspaceId": workspace_id,
                "worktreeSlug": "feature-tab",
                "tabId": "unpublished-tab"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, 400);

    // 2. Control token selecting worktree with tabId selector
    let (status, body) = http_request(
        addr,
        "POST",
        "/api/v1/workspace/select",
        Some(&token_ctrl),
        Some(
            &serde_json::json!({
                "workspaceId": workspace_id,
                "worktreeSlug": "feature-tab",
                "tabId": "tab-term-selected"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, 200);
    let select_resp: serde_json::Value = serde_json::from_str(&body).expect("select json");
    assert_eq!(select_resp["workspaceId"], workspace_id);
    assert_eq!(select_resp["worktreeSlug"], "feature-tab");
    assert_eq!(select_resp["tabId"], "tab-term-selected");

    // Per-device selection (todo 11, IS-4): the selection is recorded as the
    // requesting device's own focus; no desktop focus event is emitted.
    assert!(
        event_received.lock().is_none(),
        "remote selection must not emit a desktop focus event"
    );
    let own = state
        .device_selection(&device_ctrl.id)
        .expect("device selection recorded");
    assert_eq!(own.workspace_id.as_deref(), Some(workspace_id));
    assert_eq!(own.tab_id.as_deref(), Some("tab-term-selected"));

    // Creation shares selection validation and records per-device focus.
    for (token, slug, tab_id, expected) in [
        (Some(token_view.as_str()), "feature-tab", None, 403),
        (None, "feature-tab", None, 401),
        (Some(token_ctrl.as_str()), "missing-worktree", None, 400),
        (
            Some(token_ctrl.as_str()),
            "feature-tab",
            Some("tab-term-selected"),
            400,
        ),
        // Opening the terminal needs the daemon, which this gateway-only fixture lacks.
        (Some(token_ctrl.as_str()), "feature-tab", None, 503),
    ] {
        let mut request = serde_json::json!({
            "workspaceId": workspace_id,
            "worktreeSlug": slug,
            "createTerminal": true,
        });
        if let Some(tab_id) = tab_id {
            request["tabId"] = tab_id.into();
        }
        let (status, body) = http_request(
            addr,
            "POST",
            "/api/v1/workspace/select",
            token,
            Some(&request.to_string()),
        )
        .await;
        assert_eq!(status, expected, "{body}");
        assert!(
            !body.contains(&repo_root.to_string_lossy().to_string()),
            "no local path may leak"
        );
        assert!(
            event_received.lock().is_none(),
            "remote selection must not emit a desktop focus event"
        );
    }

    // 3. Primary worktree selection (without worktreeSlug) with tab selector
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some(workspace_id.to_string()),
        worktree_slug: None,
        worktree_label: Some("main".to_string()),
        session_id: None,
        attention_inventory: Vec::new(),
        session_attention: Vec::new(),
        tab_id: Some("tab-primary-2".to_string()),
        terminal_tabs: vec![crate::remote::protocol::RemoteTerminalTabInfo {
            id: "tab-primary-2".to_string(),
            label: "Terminal 2".to_string(),
            ..Default::default()
        }],
    });
    let (status, body) = http_request(
        addr,
        "POST",
        "/api/v1/workspace/select",
        Some(&token_ctrl),
        Some(
            &serde_json::json!({
                "workspaceId": workspace_id,
                "tabId": "tab-primary-2"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, 200);
    let select_primary_resp: serde_json::Value = serde_json::from_str(&body).expect("select json");
    assert_eq!(select_primary_resp["workspaceId"], workspace_id);
    assert_eq!(select_primary_resp["tabId"], "tab-primary-2");
    assert!(
        select_primary_resp.get("worktreeSlug").is_none()
            || select_primary_resp["worktreeSlug"].is_null()
    );

    // Per-device selection, not a desktop focus event.
    assert!(
        event_received.lock().is_none(),
        "remote selection must not emit a desktop focus event"
    );
    let own_primary = state
        .device_selection(&device_ctrl.id)
        .expect("device selection recorded");
    assert_eq!(own_primary.workspace_id.as_deref(), Some(workspace_id));
    assert_eq!(own_primary.tab_id.as_deref(), Some("tab-primary-2"));

    // 4. GET /api/v1/workspace/state contains safe active terminal tab descriptors
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some(workspace_id.to_string()),
        worktree_slug: Some("feature-tab".to_string()),
        worktree_label: Some("feature-tab".to_string()),
        session_id: Some("sess-1".to_string()),
        tab_id: Some("tab-term-selected".to_string()),
        attention_inventory: Vec::new(),
        session_attention: Vec::new(),
        terminal_tabs: vec![
            crate::remote::protocol::RemoteTerminalTabInfo {
                id: "tab-term-selected".to_string(),
                label: "Terminal 1".to_string(),
                ..Default::default()
            },
            crate::remote::protocol::RemoteTerminalTabInfo {
                id: "tab-term-other".to_string(),
                label: "Terminal 2".to_string(),
                ..Default::default()
            },
        ],
    });

    // Read as the device that never selected: it follows the desktop. The controlling device
    // keeps its own primary-worktree selection, so another worktree's tabs are not its view.
    let (status, body) = http_request(
        addr,
        "GET",
        "/api/v1/workspace/state",
        Some(&token_view),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let ws_state: RemoteWorkspaceState = serde_json::from_str(&body).expect("workspace state");
    assert_eq!(
        ws_state.active_context.tab_id.as_deref(),
        Some("tab-term-selected")
    );
    assert_eq!(ws_state.active_context.terminal_tabs.len(), 2);
    assert_eq!(
        ws_state.active_context.terminal_tabs[0].id,
        "tab-term-selected"
    );
    assert_eq!(ws_state.active_context.terminal_tabs[0].label, "Terminal 1");
    assert_eq!(
        ws_state.active_context.terminal_tabs[1].id,
        "tab-term-other"
    );
    assert_eq!(ws_state.active_context.terminal_tabs[1].label, "Terminal 2");
    assert!(!body.contains(dir.path().to_str().expect("temp utf-8")));
}

#[test]
fn test_remote_terminal_tab_info_serializes_and_deserializes_session_id() {
    use crate::remote::protocol::RemoteTerminalTabInfo;

    let tab = RemoteTerminalTabInfo {
        id: "tab-1".to_string(),
        label: "build".to_string(),
        session_id: Some("session-abc-123".to_string()),
        ..Default::default()
    };

    let serialized = serde_json::to_string(&tab).expect("serialize tab");
    assert!(
        serialized.contains("\"sessionId\":\"session-abc-123\""),
        "Serialized tab must contain sessionId, got: {serialized}"
    );

    // Deserialization with camelCase "sessionId"
    let parsed: RemoteTerminalTabInfo =
        serde_json::from_str(&serialized).expect("deserialize camelCase");
    assert_eq!(parsed.session_id.as_deref(), Some("session-abc-123"));

    // Deserialization with snake_case "session_id" alias
    let snake_json = serde_json::json!({
        "id": "tab-2",
        "label": "test",
        "session_id": "session-snake-456"
    });
    let parsed_snake: RemoteTerminalTabInfo =
        serde_json::from_value(snake_json).expect("deserialize snake_case");
    assert_eq!(
        parsed_snake.session_id.as_deref(),
        Some("session-snake-456")
    );
}

#[tokio::test]
async fn test_repeated_workspace_state_reads_do_not_rerun_git_discovery_and_refresh_on_change() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let repo_root = dir.path().join("repo");
    std::fs::create_dir_all(&repo_root).unwrap();
    crate::worktree::run_git(&repo_root, &["init"]).expect("git init");
    crate::worktree::run_git(
        &repo_root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "initial",
        ],
    )
    .expect("git commit");

    let registry = crate::worktree::WorkspaceRegistry::new();
    let workspace_id = "ws-cache-test";
    registry
        .register(workspace_id, &repo_root)
        .expect("register");

    let terminal_service = Arc::new(TerminalService::default());
    let state = Arc::new(RemoteGatewayState::new(terminal_service, registry.clone()));
    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::LocalNetwork,
        port: 0,
        allow_control: true,
        relay_url: None,
    };
    let (handle, addr) = start_remote_server(Arc::clone(&state))
        .await
        .expect("start server");

    let code_ctrl = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token_ctrl, _) = state
        .auth_manager
        .exchange_pairing_code(&code_ctrl, "ControlDevice")
        .expect("pair ctrl");

    // First request: triggers initial snapshot build
    let (status1, _body1) = http_request(
        addr,
        "GET",
        "/api/v1/workspace/state",
        Some(&token_ctrl),
        None,
    )
    .await;
    assert_eq!(status1, 200);
    assert_eq!(
        state.snapshot_build_count(),
        1,
        "Initial request must build snapshot once"
    );

    // Repeated requests (e.g. mobile terminal switching / rapid state polls):
    // MUST NOT rerun git discovery or rebuild snapshot
    for _ in 0..5 {
        let (status, _) = http_request(
            addr,
            "GET",
            "/api/v1/workspace/state",
            Some(&token_ctrl),
            None,
        )
        .await;
        assert_eq!(status, 200);
        let (status_sess, _) =
            http_request(addr, "GET", "/api/v1/sessions", Some(&token_ctrl), None).await;
        assert_eq!(status_sess, 200);
    }
    assert_eq!(
        state.snapshot_build_count(),
        1,
        "Repeated workspace-state and sessions reads must reuse cached snapshot without rerunning git discovery"
    );

    // Now modify workspace registration / worktrees:
    let manager = registry.manager(workspace_id).expect("manager");
    let ident = WorktreeIdentity {
        ws_id: workspace_id.to_string(),
        slug: "feat-new".to_string(),
    };
    let wt_path = manager
        .worktree_path_for(&ident.ws_id, &ident.slug)
        .expect("wt path");
    manager
        .create_worktree(crate::worktree::CreateWorktreeOptions::new(
            &ident.ws_id,
            &ident.slug,
            &wt_path,
        ))
        .expect("create worktree");

    // Subsequent request must detect change and refresh cache
    let (status_after, body_after) = http_request(
        addr,
        "GET",
        "/api/v1/workspace/state",
        Some(&token_ctrl),
        None,
    )
    .await;
    assert_eq!(status_after, 200);
    assert_eq!(
        state.snapshot_build_count(),
        2,
        "Snapshot must refresh after worktree creation"
    );
    let ws_state: RemoteWorkspaceState = serde_json::from_str(&body_after).expect("parse state");
    assert!(
        ws_state
            .worktrees
            .iter()
            .any(|w| w.worktree_slug.as_deref() == Some("feat-new")),
        "Refreshed snapshot must contain newly created worktree"
    );

    handle.stop();
}

#[tokio::test]
async fn test_workspace_snapshot_refreshes_external_git_worktree_changes_after_interval() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let repo_root = dir.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("create repo");
    crate::worktree::run_git(&repo_root, &["init"]).expect("git init");
    crate::worktree::run_git(
        &repo_root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "initial",
        ],
    )
    .expect("git commit");

    let registry = crate::worktree::WorkspaceRegistry::new();
    let workspace_id = "ws-external-refresh";
    registry
        .register(workspace_id, &repo_root)
        .expect("register");
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        registry.clone(),
    ));
    let initial_time = std::time::Instant::now();

    let initial = state
        .workspace_snapshot_at(initial_time)
        .await
        .expect("initial snapshot");
    assert!(!initial
        .worktrees_for(workspace_id, None)
        .iter()
        .any(|worktree| worktree.worktree_label.as_deref() == Some("external-change")));

    let manager = registry.manager(workspace_id).expect("manager");
    let identity = WorktreeIdentity {
        ws_id: workspace_id.to_string(),
        slug: "external-change".to_string(),
    };
    let external_path = manager
        .worktree_path_for(&identity.ws_id, &identity.slug)
        .expect("external path");
    let external_path_text = external_path.to_string_lossy().into_owned();
    crate::worktree::run_git(
        &repo_root,
        &[
            "worktree",
            "add",
            "-b",
            "external-change",
            &external_path_text,
        ],
    )
    .expect("external git worktree add");

    let before_interval = state
        .workspace_snapshot_at(
            initial_time + crate::remote::state::WORKSPACE_SNAPSHOT_REFRESH_INTERVAL / 2,
        )
        .await
        .expect("cached snapshot");
    assert!(!before_interval
        .worktrees_for(workspace_id, None)
        .iter()
        .any(|worktree| worktree.worktree_label.as_deref() == Some("external-change")));

    let refreshed = state
        .workspace_snapshot_at(
            initial_time + crate::remote::state::WORKSPACE_SNAPSHOT_REFRESH_INTERVAL,
        )
        .await
        .expect("refreshed snapshot after interval");
    assert!(refreshed
        .worktrees_for(workspace_id, None)
        .iter()
        .any(|worktree| worktree.worktree_label.as_deref() == Some("external-change")));
    assert_eq!(state.snapshot_build_count(), 2);
}

#[tokio::test]
async fn test_workspace_snapshot_started_before_revision_change_is_not_marked_current() {
    let registry = crate::worktree::WorkspaceRegistry::new();
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        registry.clone(),
    ));
    let initial_time = std::time::Instant::now();
    let dir = tempfile::TempDir::new().expect("tempdir");
    let hook_registry = registry.clone();
    let hook_path = dir.path().to_path_buf();
    let hook_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_fired_for_callback = Arc::clone(&hook_fired);
    state.set_snapshot_post_build_hook(Some(Arc::new(move || {
        if !hook_fired_for_callback.swap(true, std::sync::atomic::Ordering::AcqRel) {
            hook_registry
                .register("registered-during-discovery", &hook_path)
                .expect("register workspace during discovery");
        }
    })));

    let built = state
        .workspace_snapshot_at(initial_time)
        .await
        .expect("snapshot built before overlapping registration");
    assert!(built.projects(None).is_empty());
    assert!(hook_fired.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(state.snapshot_build_count(), 1);
    state.set_snapshot_post_build_hook(None);

    let rebuilt = state
        .workspace_snapshot_at(initial_time)
        .await
        .expect("revision mismatch rebuilds");
    assert!(rebuilt
        .projects(None)
        .iter()
        .any(|project| project.workspace_id == "registered-during-discovery"));
    assert_eq!(state.snapshot_build_count(), 2);
}

#[tokio::test]
async fn test_concurrent_cold_snapshot_requests_coalesce_to_one_git_discovery() {
    let registry = crate::worktree::WorkspaceRegistry::new();
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        registry,
    ));
    let (build_reached_tx, build_reached_rx) = tokio::sync::oneshot::channel();
    let build_reached_tx = Arc::new(std::sync::Mutex::new(Some(build_reached_tx)));
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    state.set_snapshot_post_build_hook(Some(Arc::new({
        let build_reached_tx = Arc::clone(&build_reached_tx);
        let release_rx = Arc::clone(&release_rx);
        move || {
            if let Some(sender) = build_reached_tx.lock().expect("signal lock").take() {
                let _ = sender.send(());
                release_rx
                    .lock()
                    .expect("release lock")
                    .recv()
                    .expect("release build");
            }
        }
    })));

    let first_state = Arc::clone(&state);
    let first = tokio::spawn(async move { first_state.workspace_snapshot().await });
    build_reached_rx.await.expect("first build reaches hook");

    let second_state = Arc::clone(&state);
    let mut second = Box::pin(async move { second_state.workspace_snapshot().await });
    tokio::select! {
        result = &mut second => panic!("second request completed before the in-flight build: {result:?}"),
        _ = tokio::task::yield_now() => {}
    }

    release_tx.send(()).expect("release first build");
    first.await.expect("first join").expect("first snapshot");
    second.await.expect("second snapshot");
    state.set_snapshot_post_build_hook(None);

    assert_eq!(state.snapshot_build_count(), 1);
}

/// Resolves the Tailscale overlay to loopback.
///
/// The legacy peer test needs a running gateway, not an external listener, so resolving the
/// overlay to loopback keeps the test off the workstation's real Tailscale interface and binds
/// no address that a fresh CI VM does not own.
struct LoopbackOverlayResolver;

impl crate::remote::state::InterfaceResolver for LoopbackOverlayResolver {
    fn local_network_address(&self) -> Result<std::net::Ipv4Addr, String> {
        Err("no local network interface".into())
    }

    fn tailscale_address(&self) -> Result<std::net::Ipv4Addr, String> {
        Ok(std::net::Ipv4Addr::LOCALHOST)
    }
}

#[tokio::test]
async fn test_remote_gateway_legacy_peer_attach_write_output_exit_and_listing() {
    use crate::daemon::protocol::{
        DaemonRequest, DaemonResponse, DaemonSessionDetails, DaemonStreamMessage,
        DAEMON_PROTOCOL_VERSION,
    };
    use crate::daemon::proxy::{LegacyPeer, SessionRouter};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    #[cfg(unix)]
    use tokio::net::UnixListener;

    let dir = tempfile::TempDir::new().expect("tempdir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .expect("set mode 700");
    }
    let socket_path = dir.path().join("legacy.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind legacy socket");

    let legacy_session_id = "legacy-peer-session-42".to_string();
    let legacy_session_clone = legacy_session_id.clone();
    let legacy_session_exit = legacy_session_id.clone();

    // Spawn mock legacy daemon server
    let (input_received_tx, mut input_received_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(10);
    let (exit_tx, _) = tokio::sync::broadcast::channel::<()>(5);
    let exit_tx_for_accept = exit_tx.clone();
    let mock_server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            // 1. Handshake
            if reader.read_line(&mut line).await.is_err() || line.trim().is_empty() {
                continue;
            }
            let hs: DaemonRequest = serde_json::from_str(line.trim()).expect("parse handshake");
            assert!(matches!(hs, DaemonRequest::Handshake { .. }));
            let hs_resp = serde_json::to_string(&DaemonResponse::HandshakeOk {
                epoch: 1,
                version: DAEMON_PROTOCOL_VERSION,
                pid: std::process::id(),
                binary_path: None,
                binary_mtime_ms: None,
                daemon_version: None,
                // Legacy remote fixture does not advertise split admission.
                capabilities: Vec::new(),
                admission_time_unix_ms: None,
            })
            .unwrap()
                + "\n";
            write_half
                .write_all(hs_resp.as_bytes())
                .await
                .expect("write handshake ok");
            write_half.flush().await.unwrap();

            // Loop handling requests (DescribeSession, Attach, Write, etc.)
            line.clear();
            let legacy_session_for_stream = legacy_session_clone.clone();
            let legacy_session_for_exit = legacy_session_exit.clone();
            let input_tx = input_received_tx.clone();
            let exit_tx = exit_tx_for_accept.clone();
            let mut exit_rx = exit_tx_for_accept.subscribe();

            tokio::spawn(async move {
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    let req: DaemonRequest = serde_json::from_str(line.trim()).expect("parse req");
                    line.clear();
                    match req {
                        DaemonRequest::ListSessions => {
                            let resp = serde_json::to_string(&DaemonResponse::ListSessionsOk {
                                epoch: 1,
                                sessions: vec![legacy_session_for_stream.clone()],
                            })
                            .unwrap()
                                + "\n";
                            write_half.write_all(resp.as_bytes()).await.unwrap();
                            write_half.flush().await.unwrap();
                        }
                        DaemonRequest::RemoteSessionDetails { session_id: _ } => {
                            let resp =
                                serde_json::to_string(&DaemonResponse::RemoteSessionDetailsOk {
                                    details: None,
                                    legacy_direct_ssh: false,
                                    paired: None,
                                })
                                .unwrap()
                                    + "\n";
                            write_half.write_all(resp.as_bytes()).await.unwrap();
                            write_half.flush().await.unwrap();
                        }
                        DaemonRequest::DescribeSession { session_id } => {
                            let resp = serde_json::to_string(&DaemonResponse::DescribeSessionOk {
                                daemon_epoch: None,
                                session: DaemonSessionDetails {
                                    session_id,
                                    workspace_id: Some("mock-ws".into()),
                                    worktree: None,
                                    cwd: Some("/mock/path".into()),
                                    cols: 80,
                                    rows: 24,
                                    running: true,
                                    start_sequence: Some(1),
                                    end_sequence: Some(1),
                                    last_output_age_ms: None,
                                    suspended: false,
                                    reader_paused: None,
                                    kernel_stopped: None,
                                    registry_suspended: None,
                                    suspension_source: None,
                                    incarnation: None, // Legacy remote fixture.
                                    recovery_authority: None,
                                    is_paired_proxy: None,
                                    generation: None,
                                    stream_attachments: None,
                                    target_epoch: None,
                                    continuity: None,
                                    agent_type: None,
                                    provider_session: None,
                                    agent_released: None,
                                },
                            })
                            .unwrap()
                                + "\n";
                            write_half.write_all(resp.as_bytes()).await.unwrap();
                            write_half.flush().await.unwrap();
                        }
                        DaemonRequest::Attach { .. } => {
                            let resp = serde_json::to_string(&DaemonResponse::AttachOk {
                                epoch: 1,
                                session_id: legacy_session_for_stream.clone(),
                                start_sequence: Some(1),
                                end_sequence: Some(1),
                                gap: None,
                                history: bytes::Bytes::from(b"legacy history snapshot\n".to_vec()),
                                pty_cols: Some(80),
                                pty_rows: Some(24),
                                history_segments: Vec::new(),
                                remote_generation: None,
                                binary_output: false,
                                vt_query_ownership:
                                    crate::daemon::protocol::VtQueryOwnership::Client,
                            })
                            .unwrap()
                                + "\n";
                            write_half.write_all(resp.as_bytes()).await.unwrap();
                            write_half.flush().await.unwrap();

                            // Send an output stream message
                            let out = serde_json::to_string(&DaemonStreamMessage::Output {
                                session_id: std::borrow::Cow::Borrowed(&legacy_session_for_stream),
                                sequence: 2,
                                data: bytes::Bytes::from_static(b"legacy live chunk\n"),
                                metrics_read_unix_micros: None,
                            })
                            .unwrap()
                                + "\n";
                            write_half.write_all(out.as_bytes()).await.unwrap();
                            write_half.flush().await.unwrap();

                            // Keep stream open until exit is triggered
                            let _ = exit_rx.recv().await;
                            let exit = serde_json::to_string(&DaemonStreamMessage::Exit {
                                session_id: std::borrow::Cow::Borrowed(&legacy_session_for_exit),
                                exit_code: Some(0),
                                exit_reason: None,
                                incarnation: None,
                            })
                            .unwrap()
                                + "\n";
                            let _ = write_half.write_all(exit.as_bytes()).await;
                            let _ = write_half.flush().await;
                            break;
                        }
                        DaemonRequest::Write {
                            session_id: _,
                            data,
                            ..
                        } => {
                            input_tx.send(data).await.unwrap();
                            let resp =
                                serde_json::to_string(&DaemonResponse::WriteOk).unwrap() + "\n";
                            write_half.write_all(resp.as_bytes()).await.unwrap();
                            write_half.flush().await.unwrap();

                            // Trigger exit on attach stream after write
                            let _ = exit_tx.send(());
                        }
                        DaemonRequest::Resize { .. } => {
                            let resp =
                                serde_json::to_string(&DaemonResponse::ResizeOk).unwrap() + "\n";
                            write_half.write_all(resp.as_bytes()).await.unwrap();
                            write_half.flush().await.unwrap();
                        }
                        _ => {}
                    }
                }
            });
        }
    });

    let terminal_service = Arc::new(TerminalService::default());
    let session_router = Arc::new(SessionRouter::new(terminal_service));
    let legacy_peer = Arc::new(LegacyPeer::new(
        socket_path,
        vec![legacy_session_id.clone()],
    ));
    session_router.add_legacy_peer(Arc::clone(&legacy_peer));

    let state = Arc::new(RemoteGatewayState::new_with_backend(
        session_router,
        crate::worktree::WorkspaceRegistry::new(),
    ));

    // Configure and start remote server
    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::Tailscale,
        port: 0,
        allow_control: true,
        relay_url: None,
    };
    let pairing_code = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&pairing_code, "LegacyPeerTestDevice")
        .expect("pair device");
    // Per-device grant (todo 9): the device may attach the legacy-peer session.
    grant_device(&state, &device.id, "mock-ws", None);

    let (server_handle, addr) =
        start_remote_server_with_resolver(Arc::clone(&state), Arc::new(LoopbackOverlayResolver))
            .await
            .expect("start remote server");

    // Set active desktop selection to legacy session
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("mock-ws".into()),
        worktree_slug: None,
        worktree_label: Some("main".into()),
        session_id: Some(legacy_session_id.clone()),
        tab_id: Some("tab-1".into()),
        terminal_tabs: Vec::new(),
        attention_inventory: Vec::new(),
        session_attention: Vec::new(),
    });

    // 1. Verify merged session listing / active lookup returns legacy session via HTTP API
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("http://{addr}/api/v1/sessions"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("GET /api/v1/sessions");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body = resp.text().await.expect("read sessions body");
    let sessions: Vec<RemoteTerminalSession> =
        serde_json::from_str(&body).expect("parse sessions json");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, legacy_session_id);
    assert!(sessions[0].running);

    // 2. Connect WebSocket to legacy session
    let mut ws = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        open_ws_stream(
            addr,
            &format!("/api/v1/terminal/{legacy_session_id}"),
            Some(&token),
        ),
    )
    .await
    .expect("connect legacy terminal ws");

    // 3. Read initial snapshot frame
    let snapshot_frame = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        read_server_ws_frame(&mut ws),
    )
    .await
    .expect("read initial snapshot");
    let ServerWebSocketFrame::Binary(snapshot_bytes) = snapshot_frame else {
        panic!("expected binary snapshot frame");
    };
    assert!(
        String::from_utf8_lossy(&snapshot_bytes).contains("legacy history snapshot"),
        "snapshot must contain legacy history"
    );

    // 4. Read output frame (the live chunk emitted upon attach)
    let output_frame = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        read_server_ws_frame(&mut ws),
    )
    .await
    .expect("read output frame");
    let ServerWebSocketFrame::Binary(output_bytes) = output_frame else {
        panic!("expected binary output frame");
    };
    assert!(
        String::from_utf8_lossy(&output_bytes).contains("legacy live chunk"),
        "output must contain live chunk"
    );

    // Recovery classification returns no remote-runtime metadata for this local
    // PTY. That must not evict the route needed by the subsequent input write.
    assert!(
        legacy_peer.contains_session(&legacy_session_id),
        "local legacy PTY route must survive absent remote-runtime metadata"
    );

    // 5. Send binary input over WS and verify mock server receives it
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        write_client_ws_frame(&mut ws, 0x02, b"hello legacy peer\n"),
    )
    .await
    .expect("write binary input over ws");

    let received_input =
        tokio::time::timeout(std::time::Duration::from_secs(3), input_received_rx.recv())
            .await
            .expect("receive input on mock server")
            .expect("input data");
    assert_eq!(received_input, b"hello legacy peer\n");

    // 6. Verify WS closes cleanly upon exit
    let close_frame = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        read_server_ws_frame(&mut ws),
    )
    .await
    .expect("read close frame");
    assert!(
        matches!(close_frame, ServerWebSocketFrame::Close),
        "WS must close on exit"
    );

    server_handle.stop();
    mock_server.abort();
}

#[tokio::test]
async fn test_headless_handover_workspace_state_selects_live_session_without_desktop_selection() {
    use crate::daemon::protocol::{
        DaemonRequest, DaemonResponse, DaemonSessionDetails, DaemonStreamMessage,
        DAEMON_PROTOCOL_VERSION,
    };
    use crate::daemon::proxy::{LegacyPeer, SessionRouter};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    #[cfg(unix)]
    use tokio::net::UnixListener;

    let dir = tempfile::TempDir::new().expect("tempdir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .expect("set mode 700");
    }
    let socket_path = dir.path().join("legacy.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind legacy socket");

    let legacy_session_id = "legacy-peer-session-handover-99".to_string();
    let legacy_session_clone = legacy_session_id.clone();

    let (exit_tx, _) = tokio::sync::broadcast::channel::<()>(5);
    let exit_tx_for_accept = exit_tx.clone();

    // Spawn mock legacy daemon server
    let mock_server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            // 1. Handshake
            if reader.read_line(&mut line).await.is_err() || line.trim().is_empty() {
                continue;
            }
            let hs: DaemonRequest = serde_json::from_str(line.trim()).expect("parse handshake");
            assert!(matches!(hs, DaemonRequest::Handshake { .. }));
            let hs_resp = serde_json::to_string(&DaemonResponse::HandshakeOk {
                epoch: 1,
                version: DAEMON_PROTOCOL_VERSION,
                pid: std::process::id(),
                binary_path: None,
                binary_mtime_ms: None,
                daemon_version: None,
                // Legacy handover fixture does not advertise split admission.
                capabilities: Vec::new(),
                admission_time_unix_ms: None,
            })
            .unwrap()
                + "\n";
            write_half
                .write_all(hs_resp.as_bytes())
                .await
                .expect("write handshake ok");
            write_half.flush().await.unwrap();

            // Loop handling requests
            line.clear();
            let legacy_session_for_stream = legacy_session_clone.clone();
            let mut exit_rx = exit_tx_for_accept.subscribe();

            tokio::spawn(async move {
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    let req: DaemonRequest = serde_json::from_str(line.trim()).expect("parse req");
                    line.clear();
                    match req {
                        DaemonRequest::ListSessions => {
                            let resp = serde_json::to_string(&DaemonResponse::ListSessionsOk {
                                epoch: 1,
                                sessions: vec![legacy_session_for_stream.clone()],
                            })
                            .unwrap()
                                + "\n";
                            write_half.write_all(resp.as_bytes()).await.unwrap();
                            write_half.flush().await.unwrap();
                        }
                        DaemonRequest::RemoteSessionDetails { session_id: _ } => {
                            let resp =
                                serde_json::to_string(&DaemonResponse::RemoteSessionDetailsOk {
                                    details: None,
                                    legacy_direct_ssh: false,
                                    paired: None,
                                })
                                .unwrap()
                                    + "\n";
                            write_half.write_all(resp.as_bytes()).await.unwrap();
                            write_half.flush().await.unwrap();
                        }
                        DaemonRequest::DescribeSession { session_id } => {
                            let resp = serde_json::to_string(&DaemonResponse::DescribeSessionOk {
                                daemon_epoch: None,
                                session: DaemonSessionDetails {
                                    session_id,
                                    workspace_id: Some("mock-handover-ws".into()),
                                    worktree: None,
                                    cwd: Some("/mock/handover".into()),
                                    cols: 80,
                                    rows: 24,
                                    running: true,
                                    start_sequence: Some(1),
                                    end_sequence: Some(1),
                                    last_output_age_ms: None,
                                    suspended: false,
                                    reader_paused: None,
                                    kernel_stopped: None,
                                    registry_suspended: None,
                                    suspension_source: None,
                                    incarnation: None, // Legacy handover fixture.
                                    recovery_authority: None,
                                    is_paired_proxy: None,
                                    generation: None,
                                    stream_attachments: None,
                                    target_epoch: None,
                                    continuity: None,
                                    agent_type: None,
                                    provider_session: None,
                                    agent_released: None,
                                },
                            })
                            .unwrap()
                                + "\n";
                            write_half.write_all(resp.as_bytes()).await.unwrap();
                            write_half.flush().await.unwrap();
                        }
                        DaemonRequest::Attach { .. } => {
                            let resp = serde_json::to_string(&DaemonResponse::AttachOk {
                                epoch: 1,
                                session_id: legacy_session_for_stream.clone(),
                                start_sequence: Some(1),
                                end_sequence: Some(1),
                                gap: None,
                                history: bytes::Bytes::from(b"legacy handover snapshot\n".to_vec()),
                                pty_cols: Some(80),
                                pty_rows: Some(24),
                                history_segments: Vec::new(),
                                remote_generation: None,
                                binary_output: false,
                                vt_query_ownership:
                                    crate::daemon::protocol::VtQueryOwnership::Client,
                            })
                            .unwrap()
                                + "\n";
                            write_half.write_all(resp.as_bytes()).await.unwrap();
                            write_half.flush().await.unwrap();

                            // Send an output stream message
                            let out = serde_json::to_string(&DaemonStreamMessage::Output {
                                session_id: std::borrow::Cow::Borrowed(&legacy_session_for_stream),
                                sequence: 2,
                                data: bytes::Bytes::from_static(b"legacy handover live chunk\n"),
                                metrics_read_unix_micros: None,
                            })
                            .unwrap()
                                + "\n";
                            write_half.write_all(out.as_bytes()).await.unwrap();
                            write_half.flush().await.unwrap();

                            // Wait for test completion
                            let _ = exit_rx.recv().await;
                            break;
                        }
                        DaemonRequest::Resize { .. } => {
                            let resp =
                                serde_json::to_string(&DaemonResponse::ResizeOk).unwrap() + "\n";
                            write_half.write_all(resp.as_bytes()).await.unwrap();
                            write_half.flush().await.unwrap();
                        }
                        _ => {}
                    }
                }
            });
        }
    });

    // Fresh terminal service in new process (has NO sessions)
    let terminal_service = Arc::new(TerminalService::default());
    assert!(terminal_service.list_sessions().is_empty());

    // SessionRouter owns the predecessor's live session via LegacyPeer
    let session_router = Arc::new(SessionRouter::new(terminal_service));
    let legacy_peer = Arc::new(LegacyPeer::new(
        socket_path,
        vec![legacy_session_id.clone()],
    ));
    session_router.add_legacy_peer(legacy_peer);

    let state = Arc::new(RemoteGatewayState::new_with_backend(
        session_router,
        crate::worktree::WorkspaceRegistry::new(),
    ));

    // Configure and start remote server
    *state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::Tailscale,
        port: 0,
        allow_control: true,
        relay_url: None,
    };
    let pairing_code = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&pairing_code, "HandoverTestDevice")
        .expect("pair device");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant fixture device");

    let (server_handle, addr) =
        start_remote_server_with_resolver(Arc::clone(&state), Arc::new(LoopbackOverlayResolver))
            .await
            .expect("start remote server");

    // CRITICAL: Ensure NO desktop selection is active (headless handover state)
    assert!(state.active_selection.read().is_none());

    // Query workspace state via GET /api/v1/workspace/state
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("http://{addr}/api/v1/workspace/state"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("GET /api/v1/workspace/state");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body = resp.text().await.expect("read workspace state body");
    let ws_state: RemoteWorkspaceState =
        serde_json::from_str(&body).expect("parse workspace state json");

    // 1. Verify active_context selected the live legacy session rather than spawning a replacement
    assert_eq!(
        ws_state.active_context.session_id.as_deref(),
        Some(legacy_session_id.as_str()),
        "active_context must select the live legacy session from session_backend"
    );
    assert_eq!(
        ws_state.active_workspace_id, "mock-handover-ws",
        "active_workspace_id must align with the legacy session's workspace"
    );
    assert_eq!(
        ws_state.active_context.workspace_id.as_deref(),
        Some("mock-handover-ws"),
        "active_context workspace_id must align with the legacy session's workspace"
    );
    assert_eq!(ws_state.active_context.terminal_tabs.len(), 1);
    assert_eq!(
        ws_state.active_context.terminal_tabs[0].id,
        legacy_session_id
    );

    // 2. Verify sessions list contains only the legacy session, with running=true
    assert_eq!(
        ws_state.sessions.len(),
        1,
        "sessions must contain only the live session, not an extra auto-spawned shell"
    );
    assert_eq!(ws_state.sessions[0].session_id, legacy_session_id);
    assert!(ws_state.sessions[0].running);

    // 3. Verify terminal_service in the new process was NOT used to spawn a replacement shell
    assert!(
        state.terminal_service.list_sessions().is_empty(),
        "local terminal_service must remain empty; no replacement shell was auto-spawned"
    );

    // 4. Verify WebSocket reconnect to legacy session succeeds without desktop selection
    let mut ws = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        open_ws_stream(
            addr,
            &format!("/api/v1/terminal/{legacy_session_id}"),
            Some(&token),
        ),
    )
    .await
    .expect("connect legacy terminal ws without desktop selection");

    // Read initial snapshot frame
    let snapshot_frame = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        read_server_ws_frame(&mut ws),
    )
    .await
    .expect("read initial snapshot");
    let ServerWebSocketFrame::Binary(snapshot_bytes) = snapshot_frame else {
        panic!("expected binary snapshot frame");
    };
    assert!(
        String::from_utf8_lossy(&snapshot_bytes).contains("legacy handover snapshot"),
        "snapshot must contain legacy history"
    );

    server_handle.stop();
    mock_server.abort();
}
