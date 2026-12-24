use super::*;
use crate::remote::state::RemoteGatewayState;
use crate::terminal::TerminalOutputHub;
use crate::terminal::TerminalService;
use crate::worktree::WorkspaceRegistry;

#[tokio::test]
async fn r3_http_boundary_contract() {
    use futures_util::FutureExt;
    let root = tempfile::tempdir().unwrap();
    let server = crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("data/config")),
        Some(root.path().join("data/auth")),
    );
    let state = server.remote_state().clone();
    let mut grants = Vec::new();
    for scope in [DeviceAccessScope::Machine, DeviceAccessScope::Mirror] {
        let pin = state
            .auth_manager
            .create_scoped_pairing_code(DevicePermission::Control, scope)
            .unwrap();
        grants.push(
            state
                .auth_manager
                .exchange_pairing_code(&pin, "boundary")
                .unwrap(),
        );
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let mut task = tokio::spawn(async move {
        // Inject complete bodies ahead of the real router, without TCP upload races.
        let router = create_remote_router(state).layer(axum::middleware::from_fn(
            |mut request: axum::extract::Request, next: axum::middleware::Next| async move {
                if let Some(size) = request.headers_mut().remove("x-r3-body-size") {
                    let size = size.to_str().unwrap().parse::<usize>().unwrap();
                    assert!(matches!(size, 65_537 | 2_097_153));
                    request.headers_mut().remove(header::CONTENT_LENGTH);
                    let bytes = axum::body::Bytes::from(vec![b' '; size]);
                    *request.body_mut() =
                        if request.headers_mut().remove("x-r3-stream").is_some() {
                            axum::body::Body::from_stream(futures_util::stream::once(
                                async move { Ok::<_, std::convert::Infallible>(bytes) },
                            ))
                        } else {
                            axum::body::Body::from(bytes)
                        };
                }
                next.run(request).await
            },
        ));
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let result = std::panic::AssertUnwindSafe(async {
        let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(10)).build().unwrap();
        let mut failures = Vec::new();
        for (method, path, size, expected, code) in [
            ("POST", "workspace/projects", 65_537, 413, "PAYLOAD_TOO_LARGE"),
            ("POST", "workspace/projects", 2_097_153, 413, "PAYLOAD_TOO_LARGE"),
            ("DELETE", "workspace/projects/missing", 2_097_153, 413, "PAYLOAD_TOO_LARGE"),
            ("DELETE", "workspace/projects/%FF", 0, 400, "INVALID_REQUEST"),
            ("GET", "workspace/operations/%FF", 0, 400, "INVALID_REQUEST"),
            ("POST", "unknown", 0, 404, "NOT_FOUND"),
            ("DELETE", "unknown", 0, 404, "NOT_FOUND"),
            ("PATCH", "workspace/projects", 0, 405, "METHOD_NOT_ALLOWED"),
        ] {
            for (credential, status, error) in [(Some(grants[0].0.as_str()), expected, code), (Some(grants[1].0.as_str()), if expected == 404 || expected == 405 { expected } else {403}, if expected == 404 || expected == 405 {code} else {"MACHINE_ACCESS_REQUIRED"}), (None, if expected == 404 || expected == 405 {expected} else {401}, if expected == 404 || expected == 405 {code} else {"UNAUTHORIZED"})] {
                let response = if size > 0 {
                    // Unauthorized requests send no body; authorized requests send
                    // exactly limit+1 bytes, then stop writing before reading refusal.
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    tokio::time::timeout(Duration::from_secs(10), async {
                        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
                        let auth = credential.map(|token| format!("Authorization: Bearer {token}\r\n")).unwrap_or_default();
                        tcp.write_all(format!("{method} /api/v1/{path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Content-Length: {size}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
                        let mut wire = Vec::new();
                        if status == 413 { tcp.write_all(&vec![b' '; 65_537]).await.unwrap(); }
                        tcp.take(4097).read_to_end(&mut wire).await.unwrap();
                        assert!(wire.len() <= 4096, "bounded early refusal response");
                        let boundary = wire.windows(4).position(|v| v == b"\r\n\r\n").unwrap();
                        let head = std::str::from_utf8(&wire[..boundary]).unwrap();
                        let mut lines = head.split("\r\n");
                        let actual = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse::<u16>().unwrap();
                        let mut response = axum::http::Response::builder().status(actual);
                        for line in lines {
                            let (name, value) = line.split_once(':').unwrap();
                            response = response.header(name, value.trim());
                        }
                        let response = response.body(wire[boundary + 4..].to_vec()).unwrap();
                        assert_eq!(response.headers()["content-length"].to_str().unwrap().parse::<usize>().unwrap(), response.body().len());
                        reqwest::Response::from(response)
                    }).await.expect("early refusal must respond before body upload")
                } else {
                    let mut request = client.request(method.parse().unwrap(), format!("http://{addr}/api/v1/{path}")).body(vec![b' '; size]);
                    if let Some(token) = credential { request = request.bearer_auth(token); }
                    request.send().await.unwrap()
                };
                let actual = response.status().as_u16();
                let private = response.headers().get("cache-control").is_some_and(|v| v == "no-store");
                let bytes = response.bytes().await.unwrap();
                let envelope = serde_json::from_slice::<crate::remote::machine_protocol::ErrorEnvelope>(&bytes);
                let valid = actual == status && private && envelope.as_ref().is_ok_and(|e| e.error.code == error && !e.error.retryable && uuid::Uuid::parse_str(&e.error.request_id).is_ok());
                println!("R3 {method} {path} bytes={size} auth={} status={actual} no_store={private} expected={status}/{error} valid={valid}", credential.is_some());
                if !valid { failures.push(format!("{method} {path}: {actual}/{private}")); }
                if size > 0 {
                    for framing in ["full", "stream"] {
                        // Given the exact original bytes, with no Content-Length hint.
                        let mut request = client.request(method.parse().unwrap(), format!("http://{addr}/api/v1/{path}")).header("x-r3-body-size", size);
                        if framing == "stream" { request = request.header("x-r3-stream", "true"); }
                        if let Some(token) = credential { request = request.bearer_auth(token); }
                        // When the real router extracts a full or unknown-length body.
                        let response = request.send().await.unwrap();
                        // Then the same authorization and body-limit contract holds.
                        assert_eq!(response.status().as_u16(), status);
                        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                        let body: crate::remote::machine_protocol::ErrorEnvelope = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
                        assert_eq!(body.error.code, error);
                        assert!(!body.error.retryable);
                        assert!(uuid::Uuid::parse_str(&body.error.request_id).is_ok());
                        println!("R3 body {framing} {method} {path} bytes={size} status={status} valid=true");
                    }
                }
            }
        }
        for (status, code, retryable) in [(503, "HOST_UNAVAILABLE", true), (504, "TIMEOUT", true), (503, "MACHINE_SERVICE_UNAVAILABLE", true), (429, "CAPACITY_EXCEEDED", true), (400, "INVALID_REQUEST", false), (409, "OPERATION_OUTCOME_UNKNOWN", false)] {
            let response = machine_error(StatusCode::from_u16(status).unwrap(), code);
            let bytes = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
            let body: crate::remote::machine_protocol::ErrorEnvelope = serde_json::from_slice(&bytes).unwrap();
            println!("R3 classification {code} retryable={} expected={retryable}", body.error.retryable);
            if body.error.retryable != retryable { failures.push(code.into()); }
        }
        // Existing legacy errors and successful payloads must not be rewritten.
        let legacy = client.get(format!("http://{addr}/api/v1/sessions")).send().await.unwrap();
        assert_eq!(legacy.status(), 401);
        assert_eq!(legacy.text().await.unwrap(), "Missing auth token");
        let health = client.get(format!("http://{addr}/api/v1/health")).send().await.unwrap();
        assert_eq!(health.status(), 200);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&health.text().await.unwrap()).unwrap()["status"], "ok");
        assert!(failures.is_empty(), "boundary failures: {failures:?}");
    }).catch_unwind().await;
    stop.send(()).unwrap();
    if tokio::time::timeout(Duration::from_secs(10), &mut task)
        .await
        .is_err()
    {
        task.abort();
        let _ = task.await;
        panic!("boundary listener shutdown timed out");
    }
    assert!(tokio::net::TcpStream::connect(addr).await.is_err());
    drop(server);
    root.close().unwrap();
    println!("R3 CLEANUP listener_joined=true connection_refused=true private_root_removed=true no_pty=true");
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
#[cfg(not(feature = "native-terminal"))]
use std::time::Duration;

#[test]
fn a03_forged_exchange_fields_cannot_upgrade_mirror_authority() {
    let auth = crate::remote::auth::AuthManager::new();
    let code = auth.create_pairing_code(DevicePermission::Control);
    // The actual request decoder discards client authority claims. Only the
    // persisted owner-issued record supplies the exchange grant.
    let request: PairExchangeRequest = serde_json::from_value(serde_json::json!({
        "code": code, "deviceName": "forged desktop", "installationId": "attacker",
        "accessScope": "machine", "permission": "control", "clientType": "desktop"
    }))
    .unwrap();
    let (_, device) = auth
        .exchange_pairing_code_with_installation(
            &request.code,
            &request.device_name,
            request.installation_id.as_deref(),
        )
        .unwrap();
    assert_eq!(device.access_scope, DeviceAccessScope::Mirror);
}

#[test]
fn test_phase4_server_valid_socket_target_allows_browser() {
    assert!(valid_socket_target("/api/v1/browser/b1"));
    assert!(!valid_socket_target("/api/v1/browser/"));
}

async fn raw_ws_handshake(
    addr: SocketAddr,
    path_and_query: &str,
    token: Option<&str>,
) -> (StatusCode, tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("tcp connect");
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "GET {path_and_query} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{auth}\r\n"
    );
    stream.write_all(req.as_bytes()).await.expect("tcp write");

    let mut response = Vec::new();
    let mut byte = [0u8; 1];
    while !response.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).await.expect("tcp read");
        if n == 0 {
            break;
        }
        response.push(byte[0]);
    }
    let resp_str = String::from_utf8_lossy(&response);
    let status_code = resp_str
        .strip_prefix("HTTP/1.1 ")
        .and_then(|rest| rest.get(..3))
        .and_then(|code| code.parse::<u16>().ok())
        .and_then(|code| StatusCode::from_u16(code).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status_code, stream)
}

async fn read_ws_text_frame(stream: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt;
    let mut header = [0u8; 2];
    stream.read_exact(&mut header).await.expect("read header");
    let payload_len = (header[1] & 0x7f) as usize;
    let actual_len = if payload_len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext).await.expect("read ext");
        u16::from_be_bytes(ext) as usize
    } else {
        payload_len
    };
    let mut payload = vec![0u8; actual_len];
    stream.read_exact(&mut payload).await.expect("read payload");
    String::from_utf8(payload).expect("utf8 text frame")
}

#[tokio::test]
async fn test_phase4_gateway_browser_ws_single_use_ticket_admission() {
    let terminal_service = Arc::new(TerminalService::default());
    let registry = WorkspaceRegistry::new();
    let state = Arc::new(RemoteGatewayState::new(terminal_service, registry));
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, _device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "s5-device")
        .unwrap();
    let test_backend = Arc::new(crate::remote::browser_backend::InProcessTestBackend::new());
    test_backend.sessions.lock().await.push(
        crate::remote::browser_backend::RemoteBrowserSessionSummary {
            browser_id: "b1".into(),
            title: Some("B1".into()),
            url: Some("https://example.com".into()),
            visible: true,
        },
    );
    state.set_browser_backend(test_backend.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = create_remote_router(Arc::clone(&state));
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await
            .unwrap();
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Issue a single-use socket ticket for browser endpoint
    let ticket_body = serde_json::json!({ "target": "/api/v1/browser/b1" }).to_string();
    let ticket_resp = client
        .post(format!("http://{addr}/api/v1/socket-ticket"))
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(ticket_body)
        .send()
        .await
        .unwrap();
    assert_eq!(ticket_resp.status(), reqwest::StatusCode::OK);
    let ticket_text = ticket_resp.text().await.unwrap();
    let ticket_json: serde_json::Value = serde_json::from_str(&ticket_text).unwrap();
    let ticket = ticket_json["ticket"].as_str().unwrap();

    // 2. (a) Valid single-use ticket connects and upgrades with 101 Switching Protocols + BrowserHello
    let path_with_ticket = format!("/api/v1/browser/b1?ticket={ticket}");
    let (status, mut stream) = raw_ws_handshake(addr, &path_with_ticket, None).await;
    assert_eq!(
        status,
        StatusCode::SWITCHING_PROTOCOLS,
        "valid ticket must succeed with 101"
    );
    let hello_msg = read_ws_text_frame(&mut stream).await;
    let hello_json: serde_json::Value = serde_json::from_str(&hello_msg).unwrap();
    assert_eq!(hello_json["type"], "browserHello");
    assert_eq!(hello_json["browserId"], "b1");

    // 3. (b) Replay of same ticket must be rejected (single-use)
    let (replayed_status, _) = raw_ws_handshake(addr, &path_with_ticket, None).await;
    assert_eq!(
        replayed_status,
        StatusCode::UNAUTHORIZED,
        "replayed single-use ticket must be rejected with 401"
    );

    // 4. Connect without ticket or credentials must be rejected
    let (no_auth_status, _) = raw_ws_handshake(addr, "/api/v1/browser/b1", None).await;
    assert_eq!(
        no_auth_status,
        StatusCode::UNAUTHORIZED,
        "unauthenticated connect must be rejected with 401"
    );

    // 5. Connect with invalid ticket must be rejected
    let (fake_ticket_status, _) =
        raw_ws_handshake(addr, "/api/v1/browser/b1?ticket=fake-ticket-123", None).await;
    assert_eq!(
        fake_ticket_status,
        StatusCode::UNAUTHORIZED,
        "invalid ticket must be rejected with 401"
    );

    // 6. Direct HTTP listing when backend is active
    let list_resp = client
        .get(format!(
            "http://{addr}/api/v1/browser/sessions?workspaceId=ws1&worktreeSlug=main"
        ))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(list_resp.status(), reqwest::StatusCode::OK);

    // 7. When GUI exits: browsers become unavailable (UnavailableBrowserBackend)
    state.set_browser_backend(Arc::new(
        crate::remote::browser_backend::UnavailableBrowserBackend,
    ));
    state.bump_browser_service_epoch();

    let list_unavail = client
        .get(format!(
            "http://{addr}/api/v1/browser/sessions?workspaceId=ws1&worktreeSlug=main"
        ))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        list_unavail.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
        "unavailable backend must return 503"
    );

    let _ = stop_tx.send(());
    let _ = server_task.await;
}

/// Server-lane probe backend: records the scope every discovery call receives and
/// counts frame-receiver attachments versus owned viewer subscriptions.
#[derive(Default)]
struct ScopeProbeBackend {
    /// browser_id -> workspace_id/worktree_slug that owns it in the desktop inventory
    inventory: std::sync::Mutex<Vec<(String, String, String)>>,
    seen_scopes: std::sync::Mutex<Vec<DesktopScope>>,
    subscribe_frames_calls: Arc<std::sync::atomic::AtomicUsize>,
    viewer_subs: Arc<std::sync::atomic::AtomicUsize>,
    title_override: std::sync::Mutex<Option<String>>,
}

impl ScopeProbeBackend {
    fn with_inventory(entries: &[(&str, &str, &str)]) -> Self {
        let backend = Self::default();
        backend.inventory.lock().unwrap().extend(
            entries
                .iter()
                .map(|(b, w, s)| (b.to_string(), w.to_string(), s.to_string())),
        );
        backend
    }

    fn seen_scopes(&self) -> Vec<DesktopScope> {
        self.seen_scopes.lock().unwrap().clone()
    }

    fn frame_attachments(&self) -> usize {
        self.subscribe_frames_calls
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn live_viewer_subscriptions(&self) -> usize {
        self.viewer_subs.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn matching(
        &self,
        scope: &DesktopScope,
    ) -> Vec<crate::remote::browser_backend::RemoteBrowserSessionSummary> {
        let title = self.title_override.lock().unwrap().clone();
        self.inventory
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, ws, slug)| ws == &scope.workspace_id && slug == &scope.worktree_slug)
            .map(
                |(id, _, _)| crate::remote::browser_backend::RemoteBrowserSessionSummary {
                    browser_id: id.clone(),
                    title: title.clone().or_else(|| Some(format!("title-{id}"))),
                    url: Some("https://example.com/page".into()),
                    visible: true,
                },
            )
            .collect()
    }
}

impl RemoteBrowserBackend for ScopeProbeBackend {
    fn list_sessions<'a>(
        &'a self,
        scope: &'a DesktopScope,
    ) -> crate::remote::browser_backend::BoxFuture<
        'a,
        Result<
            Vec<crate::remote::browser_backend::RemoteBrowserSessionSummary>,
            RemoteBrowserError,
        >,
    > {
        Box::pin(async move {
            self.seen_scopes.lock().unwrap().push(scope.clone());
            Ok(self.matching(scope))
        })
    }

    fn identify_session<'a>(
        &'a self,
        scope: &'a DesktopScope,
    ) -> crate::remote::browser_backend::BoxFuture<
        'a,
        Result<
            Option<crate::remote::browser_backend::RemoteBrowserSessionSummary>,
            RemoteBrowserError,
        >,
    > {
        Box::pin(async move {
            self.seen_scopes.lock().unwrap().push(scope.clone());
            // Deliberately leaks an out-of-scope session: the server must fence it.
            Ok(self.matching(scope).into_iter().next().or_else(|| {
                self.inventory.lock().unwrap().first().map(|(id, _, _)| {
                    crate::remote::browser_backend::RemoteBrowserSessionSummary {
                        browser_id: id.clone(),
                        title: Some(format!("title-{id}")),
                        url: Some("https://example.com/page".into()),
                        visible: true,
                    }
                })
            }))
        })
    }

    fn get_state<'a>(
        &'a self,
        browser_id: &'a str,
        scope: &'a DesktopScope,
    ) -> crate::remote::browser_backend::BoxFuture<
        'a,
        Result<crate::remote::browser_backend::BrowserRemoteState, RemoteBrowserError>,
    > {
        Box::pin(async move {
            self.seen_scopes.lock().unwrap().push(scope.clone());
            Ok(crate::remote::browser_backend::BrowserRemoteState {
                browser_id: browser_id.to_string(),
                browser_instance_id: None,
                url: Some("https://example.com/page".into()),
                title: Some(format!("title-{browser_id}")),
                document_generation: "1".into(),
                viewport_revision: "1".into(),
                loading: false,
                paused: false,
                pause_reason: None,
            })
        })
    }

    fn execute_command(
        &self,
        _ctx: crate::remote::browser_backend::BrowserCommandContext,
    ) -> crate::remote::browser_backend::BoxFuture<
        '_,
        Result<crate::remote::browser_backend::BrowserCommandResult, RemoteBrowserError>,
    > {
        Box::pin(async move {
            Ok(crate::remote::browser_backend::BrowserCommandResult {
                success: true,
                value: None,
            })
        })
    }

    fn subscribe_frames<'a>(
        &'a self,
        _browser_id: &'a str,
    ) -> crate::remote::browser_backend::BoxFuture<
        'a,
        Result<tokio::sync::broadcast::Receiver<Vec<u8>>, RemoteBrowserError>,
    > {
        Box::pin(async move {
            self.subscribe_frames_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(tokio::sync::broadcast::channel(8).0.subscribe())
        })
    }

    fn subscribe_viewer<'a>(
        &'a self,
        _browser_id: &'a str,
        _device_id: &'a str,
        _viewer_instance_id: &'a str,
        options: Option<crate::remote::browser_protocol::BrowserSubscribeOptions>,
    ) -> crate::remote::browser_backend::BoxFuture<
        'a,
        Result<
            (
                String,
                u32,
                crate::remote::browser_protocol::BrowserSubscribeOptions,
                crate::remote::browser_backend::BrowserSubscribeIdentity,
            ),
            RemoteBrowserError,
        >,
    > {
        Box::pin(async move {
            self.viewer_subs
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let identity = crate::remote::browser_backend::BrowserSubscribeIdentity {
                browser_instance_id: "probe-instance".into(),
                browser_service_epoch: "1".into(),
                desktop_epoch: "1".into(),
                document_generation: "1".into(),
            };
            Ok((
                format!("probe-sub-{}", uuid::Uuid::new_v4()),
                1,
                options.unwrap_or_default(),
                identity,
            ))
        })
    }

    fn unsubscribe_viewer<'a>(
        &'a self,
        _browser_id: &'a str,
        _subscription_id: &'a str,
    ) -> crate::remote::browser_backend::BoxFuture<'a, Result<(), RemoteBrowserError>> {
        Box::pin(async move {
            let mut current = self.viewer_subs.load(std::sync::atomic::Ordering::SeqCst);
            while let Err(actual) = self.viewer_subs.compare_exchange_weak(
                current,
                current.saturating_sub(1),
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            ) {
                current = actual;
            }
            Ok(())
        })
    }

    fn capabilities(
        &self,
    ) -> crate::remote::browser_backend::BoxFuture<
        '_,
        crate::remote::browser_backend::BrowserCapabilities,
    > {
        Box::pin(async move {
            crate::remote::browser_backend::BrowserCapabilities {
                browser_available: true,
                supported_formats: vec!["jpeg".into()],
                supported_commands: vec!["getState".into()],
                max_edge: 1024,
                max_fps: 8,
            }
        })
    }
}

async fn spawn_browser_test_gateway(
    state: Arc<RemoteGatewayState>,
) -> (
    SocketAddr,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = create_remote_router(state);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await;
    });
    (addr, stop_tx, task)
}

async fn mint_browser_ticket(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: &str,
    browser_id: &str,
) -> String {
    let resp = client
        .post(format!("http://{addr}/api/v1/socket-ticket"))
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(
            serde_json::json!({ "target": format!("/api/v1/browser/{browser_id}") })
                .to_string(),
        )
        .send()
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
    json["ticket"].as_str().expect("ticket").to_string()
}

/// The awake lease counts a remote device's socket attach and its user writes. Reads, the
/// client's own timed writes (socket tickets, the panel-presence heartbeat) and refused
/// requests never move the idle deadline, so an open app alone cannot keep the host awake.
#[tokio::test]
async fn only_user_writes_and_socket_attach_from_a_remote_device_extend_the_awake_lease() {
    use futures_util::StreamExt;

    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
    ));
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws1".into()),
        worktree_slug: Some("main".into()),
        ..Default::default()
    });
    let pair = |permission, name: &str| {
        let pin = state.auth_manager.create_pairing_code(permission);
        state
            .auth_manager
            .exchange_pairing_code(&pin, name)
            .unwrap()
            .0
    };
    let token = pair(DevicePermission::Control, "awake-lease");
    let viewer = pair(DevicePermission::View, "awake-viewer");
    let (addr, stop_tx, task) = spawn_browser_test_gateway(Arc::clone(&state)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://{addr}");
    let bearer = format!("Bearer {token}");
    let lease = &state.activity_lease;

    client
        .get(format!("{base}/api/v1/capabilities"))
        .header("Authorization", "Bearer not-a-device-token")
        .send()
        .await
        .unwrap();
    let resp = client
        .post(format!("{base}/api/v1/socket-ticket"))
        .header("Authorization", &bearer)
        .json(&serde_json::json!({ "target": "/api/v1/events" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert!(
        !lease.wanted(),
        "an unknown bearer and a reconnect ticket must not keep the host awake"
    );

    let ticket: serde_json::Value = resp.json().await.unwrap();
    let ticket = ticket["ticket"].as_str().expect("ticket");
    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/events?ticket={ticket}"))
            .await
            .expect("ws upgrade");
    ws.next().await.expect("snapshot").expect("snapshot frame");
    assert_eq!(lease.sockets(), 1);
    assert!(lease.wanted());
    let attached = lease.last_activity().expect("the attach is activity");

    // What the phone sends on its own while the app is open: chat polls, a capabilities
    // refresh, the panel-presence heartbeat and a reconnect ticket.
    for path in [
        "/api/v1/capabilities",
        "/api/v1/reference-chat/sess-1/history",
        "/api/v1/reference-chat/sess-1/prompt",
    ] {
        client
            .get(format!("{base}{path}"))
            .header("Authorization", &bearer)
            .send()
            .await
            .unwrap();
    }
    let heartbeat = client
        .post(format!("{base}/api/v1/push/panel-presence"))
        .header("Authorization", &bearer)
        .json(&serde_json::json!({ "visible": true }))
        .send()
        .await
        .unwrap();
    assert_ne!(heartbeat.status(), reqwest::StatusCode::UNAUTHORIZED);
    client
        .post(format!("{base}/api/v1/socket-ticket"))
        .header("Authorization", &bearer)
        .json(&serde_json::json!({ "target": "/api/v1/events" }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        lease.last_activity(),
        Some(attached),
        "polls and heartbeats must not extend the idle release"
    );

    // A known token whose write is refused does not count either.
    let refused = client
        .post(format!("{base}/api/v1/workspace/select"))
        .header("Authorization", format!("Bearer {viewer}"))
        .json(&serde_json::json!({ "workspaceId": "ws1", "worktreeSlug": "main" }))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
    state.auth_manager.set_test_clock(
        unix_now_secs() + crate::remote::auth::TOKEN_ABSOLUTE_LIFETIME_SECS + 60,
    );
    let expired = client
        .post(format!("{base}/api/v1/workspace/select"))
        .header("Authorization", &bearer)
        .json(&serde_json::json!({ "workspaceId": "ws1", "worktreeSlug": "main" }))
        .send()
        .await
        .unwrap();
    state.auth_manager.set_test_clock(0);
    assert_eq!(expired.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        lease.last_activity(),
        Some(attached),
        "a 401 or 403 answer must not extend the idle release"
    );

    let selected = client
        .post(format!("{base}/api/v1/workspace/select"))
        .header("Authorization", &bearer)
        .json(&serde_json::json!({ "workspaceId": "ws1", "worktreeSlug": "main" }))
        .send()
        .await
        .unwrap();
    assert!(!matches!(
        selected.status(),
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ));
    assert!(
        lease.last_activity().is_some_and(|at| at > attached),
        "a user write from the device extends the idle release"
    );

    drop(ws);
    let _ = stop_tx.send(());
    task.abort();
}

/// Only a device bearer starts an awake turn: the desktop's own chat (in-process under
/// DESKTOP_REFERENCE_TRUST) and the loopback browser session are local use.
#[tokio::test]
async fn the_desktop_bridge_and_the_loopback_session_never_start_an_awake_turn() {
    let mut bearer = HeaderMap::new();
    bearer.insert(
        header::AUTHORIZATION,
        axum::http::HeaderValue::from_static("Bearer device-token"),
    );
    assert!(request_is_remote_device(&bearer));
    assert!(!request_is_remote_device(&HeaderMap::new()));
    let desktop = DESKTOP_REFERENCE_TRUST
        .scope(desktop_reference_device(), async {
            request_is_remote_device(&bearer)
        })
        .await;
    assert!(
        !desktop,
        "the desktop bridge is local use even with a bearer"
    );
    let cookie = COOKIE_AUTHENTICATED_DEVICE
        .scope(
            CookieAuthenticatedDevice(desktop_reference_device()),
            async { request_is_remote_device(&HeaderMap::new()) },
        )
        .await;
    assert!(!cookie, "the loopback browser session is local use");
}

/// R4-3: the desktop scope is derived server-side from the authenticated
/// connection's authoritative selection. A blank or forged query scope may never
/// widen the visible inventory, identify may not return a hidden session, and
/// attaching to a browser outside the inventory is refused.
#[tokio::test]
async fn test_r4_3_desktop_scope_is_derived_server_side_not_from_query() {
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
    ));
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&pin, "scope-device")
        .unwrap();

    let backend = Arc::new(ScopeProbeBackend::with_inventory(&[
        ("b-shared", "ws-shared", "main"),
        ("b-other", "ws-other", "rogue"),
    ]));
    state.set_browser_backend(backend.clone());
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws-shared".into()),
        worktree_slug: Some("main".into()),
        ..Default::default()
    });

    let (addr, stop_tx, task) = spawn_browser_test_gateway(Arc::clone(&state)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Blank query: the server must supply the derived scope, not an empty one
    //    (an empty workspace_id lists every session on in-process backends).
    let listed: serde_json::Value = serde_json::from_str(
        &client
            .get(format!("http://{addr}/api/v1/browser/sessions"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        listed.as_array().map(Vec::len),
        Some(1),
        "blank query must resolve to the derived desktop scope: {listed}"
    );
    assert_eq!(listed[0]["browserId"], "b-shared");

    // 2. A forged query scope must be ignored entirely.
    let forged: serde_json::Value = serde_json::from_str(
        &client
            .get(format!(
                "http://{addr}/api/v1/browser/sessions?workspaceId=ws-other&worktreeSlug=rogue"
            ))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        forged[0]["browserId"], "b-shared",
        "forged scope must not widen visibility"
    );
    for scope in backend.seen_scopes() {
        assert_eq!(
            (scope.workspace_id.as_str(), scope.worktree_slug.as_str()),
            ("ws-shared", "main"),
            "backend must only ever receive the server-derived scope"
        );
    }

    // 3. identify must not fall back to an out-of-scope session.
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws-empty".into()),
        worktree_slug: Some("main".into()),
        ..Default::default()
    });
    let identified: serde_json::Value = serde_json::from_str(
        &client
            .get(format!("http://{addr}/api/v1/browser/identify"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(
        identified["browser"].is_null(),
        "identify must not reveal a session outside the shared inventory: {identified}"
    );

    // 4. Discovery output is routed through the public sanitizer (R4-17).
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws-shared".into()),
        worktree_slug: Some("main".into()),
        ..Default::default()
    });
    *backend.title_override.lock().unwrap() =
        Some("Snapshot at /Volumes/T9-Mac/project/ferryx/x.json".into());
    let sanitized = client
        .get(format!("http://{addr}/api/v1/browser/sessions"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        !sanitized.contains("/Volumes/"),
        "discovery payload must pass through the public sanitizer: {sanitized}"
    );
    *backend.title_override.lock().unwrap() = None;

    // 5. Attaching to a browser outside the derived inventory is refused.
    let ticket = mint_browser_ticket(&client, addr, &token, "b-other").await;
    let (status, _) = raw_ws_handshake(
        addr,
        &format!("/api/v1/browser/b-other?ticket={ticket}"),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "attaching outside the authorized inventory must be refused"
    );

    // 6. With no desktop selection at all, nothing is listed and nothing attaches.
    state.clear_active_selection();
    let none_listed: serde_json::Value = serde_json::from_str(
        &client
            .get(format!("http://{addr}/api/v1/browser/sessions"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        none_listed.as_array().map(Vec::len),
        Some(0),
        "absent desktop selection must not list everything: {none_listed}"
    );

    let _ = stop_tx.send(());
    let _ = task.await;
}

/// R4-4: authorization is live, not a snapshot taken at upgrade. Revoking the
/// device terminates the in-flight socket and releases its viewer slot.
#[tokio::test]
async fn test_r4_4_live_socket_terminates_on_device_revocation() {
    use futures_util::{SinkExt, StreamExt};

    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
    ));
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "revoke-device")
        .unwrap();

    let backend = Arc::new(ScopeProbeBackend::with_inventory(&[("b1", "ws1", "main")]));
    state.set_browser_backend(backend.clone());
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws1".into()),
        worktree_slug: Some("main".into()),
        ..Default::default()
    });

    let (addr, stop_tx, task) = spawn_browser_test_gateway(Arc::clone(&state)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let ticket = mint_browser_ticket(&client, addr, &token, "b1").await;

    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/api/v1/browser/b1?ticket={ticket}"
    ))
    .await
    .expect("ws upgrade");
    let _hello = ws.next().await.expect("hello").expect("hello frame");

    // Subscribe to take a real viewer slot, then observe capture start.
    let mut capture_rx = state.admission_controller.subscribe_capture();
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "type": "browserSubscribe",
            "requestId": "r-sub",
            "viewerInstanceId": "v1",
            "options": { "format": "jpeg" }
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let sub_json: serde_json::Value =
        serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
    assert_eq!(sub_json["type"], "browserSubscribed");
    assert_eq!(capture_rx.recv().await.unwrap(), ("b1".to_string(), true));

    // Revoke the device mid-session.
    assert!(state.auth_manager.revoke_device(&device.id).unwrap());

    // The live socket must terminate instead of serving the revoked device...
    let terminated = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match ws.next().await {
                None | Some(Err(_)) => break true,
                Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => break true,
                Some(Ok(_)) => continue,
            }
        }
    })
    .await
    .expect("revoked socket must terminate without waiting on a timer");
    assert!(terminated);

    // ...and its teardown must halt capture rather than leave a zero-viewer producer.
    let halted = tokio::time::timeout(Duration::from_secs(10), capture_rx.recv())
        .await
        .expect("capture-halt signal")
        .expect("capture channel open");
    assert_eq!(halted, ("b1".to_string(), false));
    assert!(!state.admission_controller.should_capture("b1"));

    let _ = stop_tx.send(());
    let _ = task.await;
}

/// R4-6: receiver attachment is passive. No frame subscription (and therefore no
/// synthetic viewer) exists before an accepted `browserSubscribe`, and teardown of
/// the last viewer halts capture and releases the owned backend subscription.
#[tokio::test]
async fn test_r4_6_receiver_attachment_is_passive_and_teardown_halts_capture() {
    use futures_util::{SinkExt, StreamExt};

    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
    ));
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&pin, "viewer-device")
        .unwrap();

    let backend = Arc::new(ScopeProbeBackend::with_inventory(&[("b1", "ws1", "main")]));
    state.set_browser_backend(backend.clone());
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws1".into()),
        worktree_slug: Some("main".into()),
        ..Default::default()
    });

    let (addr, stop_tx, task) = spawn_browser_test_gateway(Arc::clone(&state)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let ticket = mint_browser_ticket(&client, addr, &token, "b1").await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/api/v1/browser/b1?ticket={ticket}"
    ))
    .await
    .unwrap();
    let _hello = ws.next().await.unwrap().unwrap();

    // Attached but not subscribed: no frame receiver, no viewer slot, no capture.
    assert_eq!(
        backend.frame_attachments(),
        0,
        "receiver attachment must be passive until a viewer subscription is accepted"
    );
    assert_eq!(backend.live_viewer_subscriptions(), 0);
    assert!(!state.admission_controller.should_capture("b1"));

    // Subscribing creates exactly one owned viewer subscription.
    let mut capture_rx = state.admission_controller.subscribe_capture();
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "type": "browserSubscribe",
            "requestId": "r-sub",
            "viewerInstanceId": "v1",
            "options": { "format": "jpeg" }
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let sub_json: serde_json::Value =
        serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
    assert_eq!(sub_json["type"], "browserSubscribed");
    assert_eq!(capture_rx.recv().await.unwrap(), ("b1".to_string(), true));
    assert_eq!(
        backend.live_viewer_subscriptions(),
        1,
        "exactly one owned viewer subscription must exist"
    );
    assert_eq!(
        backend.frame_attachments(),
        1,
        "the frame receiver attaches once, for the accepted subscription"
    );

    // Closing the last viewer halts capture and releases the owned subscription.
    let _ = ws.close(None).await;
    let halted = tokio::time::timeout(Duration::from_secs(10), capture_rx.recv())
        .await
        .expect("capture-halt signal")
        .expect("capture channel open");
    assert_eq!(halted, ("b1".to_string(), false));
    assert!(
        !state.admission_controller.should_capture("b1"),
        "capture must never outlive its last viewer"
    );
    assert_eq!(
        backend.live_viewer_subscriptions(),
        0,
        "teardown must release every owned backend subscription"
    );

    let _ = stop_tx.send(());
    let _ = task.await;
}

#[tokio::test]
async fn a03_machine_auth_errors_are_private_json() {
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
    ));
    let response = get_capabilities(State(state), HeaderMap::new())
        .await
        .unwrap_err()
        .into_response();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "UNAUTHORIZED");
    let typed = crate::remote::machine_protocol::decode_json::<
        crate::remote::machine_protocol::ErrorEnvelope,
    >(&bytes, 4096)
    .expect("actual authentication response must satisfy A02 error contract");
    assert_eq!(typed.error.code, "UNAUTHORIZED");
}

#[tokio::test(flavor = "current_thread")]
async fn a03_identity_runs_offthread_and_revocation_fences_response() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(RemoteGatewayState::new_with_paths(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
        Some(dir.path().join("config.json")),
        Some(dir.path().join("auth.json")),
    ));
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "fixture")
        .unwrap();
    let runtime_thread = std::thread::current().id();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let entered_tx = std::sync::Mutex::new(Some(entered_tx));
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = std::sync::Mutex::new(release_rx);
    *state.identity_probe.write() = Some(Arc::new(move || {
        let offthread = std::thread::current().id() != runtime_thread;
        if let Some(tx) = entered_tx.lock().unwrap().take() {
            let _ = tx.send(offthread);
        }
        if offthread {
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
    }));
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    let request_state = Arc::clone(&state);
    let request =
        tokio::spawn(async move { get_capabilities(State(request_state), headers).await });
    let entered = tokio::time::timeout(Duration::from_secs(5), entered_rx).await;
    state.auth_manager.revoke_device(&device.id).unwrap();
    let released = release_tx.send(());
    let response = tokio::time::timeout(Duration::from_secs(5), request).await;
    assert!(
        entered.unwrap().unwrap(),
        "identity work must run off reactor"
    );
    released.unwrap();
    let response = response.unwrap().unwrap().unwrap_err().into_response();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    *state.identity_probe.write() =
        Some(Arc::new(|| panic!("revoked request probed identity")));
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    assert_eq!(
        get_capabilities(State(state), headers)
            .await
            .unwrap_err()
            .into_response()
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a03_absent_machine_service_is_private_and_unavailable() {
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
    ));
    let pin = state
        .auth_manager
        .create_scoped_pairing_code(DevicePermission::Control, DeviceAccessScope::Machine)
        .unwrap();
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&pin, "machine")
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/v1/sessions")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = super::super::session_api::create(State(state), headers, request)
        .await
        .unwrap_err()
        .into_response();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "MACHINE_SERVICE_UNAVAILABLE");
    let typed = crate::remote::machine_protocol::decode_json::<
        crate::remote::machine_protocol::ErrorEnvelope,
    >(&bytes, 4096)
    .expect("actual service response must satisfy A02 error contract");
    assert_eq!(typed.error.code, "MACHINE_SERVICE_UNAVAILABLE");
}

#[tokio::test]
async fn relay_startup_connects_without_machine_token() {
    use crate::remote::protocol::{ControlAuth, ControlAuthResponse, ControlChallenge};
    use futures_util::{SinkExt, StreamExt};
    assert!(
        std::env::var("FERRYX_MACHINE_TOKEN")
            .unwrap_or_default()
            .trim()
            .is_empty(),
        "run zero-config regression without FERRYX_MACHINE_TOKEN"
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = listener.local_addr().unwrap();
    let (authenticated_tx, authenticated_rx) = tokio::sync::oneshot::channel();
    let relay = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let challenge = ControlChallenge {
            audience: None,
            nonce: "startup-challenge".into(),
            timestamp: 1234,
            capabilities: Vec::new(),
        };
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&challenge).unwrap().into(),
            ))
            .await
            .unwrap();
        let frame = socket.next().await.unwrap().unwrap();
        let auth: ControlAuth = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert!(crate::remote::auth::verify_control_challenge(
            &auth.public_key,
            &auth.machine_id,
            "relay",
            &challenge.nonce,
            auth.timestamp,
            &auth.signature
        ));
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&ControlAuthResponse {
                    success: true,
                    error: None,
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();
        authenticated_tx.send(auth.machine_id).unwrap();
        while let Some(frame) = socket.next().await {
            if frame.is_err() {
                break;
            }
        }
    });
    let terminal = Arc::new(TerminalService::new(
        Arc::new(crate::terminal::PtyManager::new()),
        Arc::new(TerminalOutputHub::default()),
    ));
    let state = Arc::new(RemoteGatewayState::new_with_paths(
        terminal,
        WorkspaceRegistry::new(),
        None,
        None,
    ));
    {
        let mut config = state.config.write();
        config.mode = RemoteNetworkMode::Relay;
        config.port = 0;
        config.relay_url = Some(format!("http://{relay_addr}"));
    }
    let (handle, address) = start_remote_server(state).await.unwrap();
    assert!(address.ip().is_loopback());
    let machine = tokio::time::timeout(std::time::Duration::from_secs(5), authenticated_rx)
        .await
        .unwrap()
        .unwrap();
    let identity = crate::remote::auth::load_or_generate_machine_identity(
        &crate::remote::auth::canonical_identity_dir().unwrap(),
    )
    .unwrap();
    assert_eq!(machine, identity.machine_id);
    handle.stop();
    relay.abort();
}

/// Running daemon sessions must be listed for authenticated remote callers
/// regardless of desktop active selection. `active_selection` may only supply
/// extra label metadata for a matching session; it must never filter the
/// session list itself, in particular when it is `None`.
#[tokio::test]
async fn test_get_active_running_sessions_independent_of_desktop() {
    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(TerminalOutputHub::default());
    let terminal_service = Arc::new(TerminalService::new(Arc::clone(&pty), Arc::clone(&hub)));
    let registry = WorkspaceRegistry::new();
    let state = RemoteGatewayState::new(Arc::clone(&terminal_service), registry.clone());

    let shell = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
    let (session_id, mut rx) = pty
        .spawn(portable_pty::CommandBuilder::new(shell), 80, 24)
        .expect("spawn session");
    hub.register_session(&session_id);
    let session_id_clone = session_id.clone();
    let hub_clone = Arc::clone(&hub);
    tokio::spawn(async move {
        while let Some(chunk) = rx.recv().await {
            hub_clone.publish(&session_id_clone, chunk);
        }
    });

    // No active desktop selection at all.
    assert!(state.active_selection().is_none());

    let cache = WorkspaceSnapshotCache::build(&registry);
    let sessions = get_active_running_sessions(&state, &cache, &[]).await;

    assert_eq!(
        sessions.len(),
        1,
        "running daemon sessions must be returned even when active_selection is None, got: {:?}",
        sessions
    );
    assert_eq!(sessions[0].session_id, session_id);
    assert!(sessions[0].running);

    pty.close_session(&session_id)
        .await
        .expect("close fixture PTY");
}

/// A connector whose dial never answers and whose retry delay never elapses: a restored
/// descriptor stays exactly as `restore` published it (`Reconnecting`) without touching the
/// network, scheduling backoff or reading a clock. Nothing in the runtime can write the state,
/// so a test may still drive it by hand afterwards.
#[cfg(unix)]
struct NeverAnswers;

#[cfg(unix)]
impl crate::terminal::remote::Connector for NeverAnswers {
    fn connect<'a>(
        &'a self,
        _: &'a crate::terminal::remote::RemoteSessionDescriptor,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        Arc<dyn crate::terminal::remote::Transport>,
                        crate::ssh::bridge::BridgeError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(std::future::pending::<
            Result<
                Arc<dyn crate::terminal::remote::Transport>,
                crate::ssh::bridge::BridgeError,
            >,
        >())
    }
    fn delay(&self, _: u32) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::pending())
    }
}

#[cfg(unix)]
fn ssh_descriptor(
    session_id: &str,
    project_id: &str,
) -> crate::terminal::remote::RemoteSessionDescriptor {
    crate::terminal::remote::RemoteSessionDescriptor {
        backend_session_id: session_id.into(),
        target: crate::scoped_contracts::TargetRef {
            host_id: "host".into(),
            owner_id: "owner".into(),
            epoch: crate::scoped_contracts::Epoch(1),
            backend_session_id: "remote-target".into(),
        },
        config: crate::terminal::remote::RemoteSessionConfig {
            host: crate::ssh::SshHost {
                os: None,
                id: "host".into(),
                label: "host".into(),
                hostname: "127.0.0.1".into(),
                username: None,
                port: Some(1),
                identity_file: None,
                jump_host: None,
                source: crate::ssh::SshHostSource::Config,
                auth_method: crate::ssh::SshAuthMethod::Agent,
                disabled: None,
                shell: None,
            },
            environment: crate::ssh::runtime::RemoteEnvironment {
                os: None,
                platform: crate::ssh::runtime::RemotePlatform::Posix,
                executor: crate::ssh::runtime::RemoteExecutor::Sh,
                version: "test".into(),
                home: "/home".into(),
                temp: "/tmp".into(),
                git: true,
            },
            helper: crate::ssh::helper_setup::HelperLocation {
                executable: "/unused/helper".into(),
                root: "/unused".into(),
            },
            project_id: project_id.into(),
            project_path: "/srv/api".into(),
            worktree: None,
            agent_identity: None,
        },
        client_request_id: "request".into(),
        remote_cursor: crate::ssh::bridge::RemoteCursor(1),
        cols: 80,
        rows: 24,
    }
}

/// `restore` is the restart path: it registers the persisted identity and publishes
/// `Reconnecting` synchronously, before any redial can land.
#[cfg(unix)]
fn state_with_restored_ssh(
    session_id: &str,
    project_id: &str,
) -> (Arc<RemoteGatewayState>, WorkspaceSnapshotCache) {
    let terminal_service = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(
        NeverAnswers,
    )));
    let registry = WorkspaceRegistry::new();
    let state = Arc::new(RemoteGatewayState::new(
        Arc::clone(&terminal_service),
        registry.clone(),
    ));
    terminal_service
        .remote()
        .restore(ssh_descriptor(session_id, project_id))
        .expect("restore the persisted SSH descriptor");
    assert_eq!(
        terminal_service.remote().details(session_id).unwrap().state,
        crate::terminal::remote::RemoteConnectionState::Reconnecting
    );
    (state, WorkspaceSnapshotCache::build(&registry))
}

#[cfg(unix)]
fn ssh_project(workspace_id: &str) -> crate::ssh::projects::RemoteProject {
    crate::ssh::projects::RemoteProject {
        workspace_id: workspace_id.into(),
        host_id: "host".into(),
        repo_root: "/srv/api".into(),
        git_root: None,
        git_remote: None,
        git_branch: None,
        git_head: None,
        platform: None,
    }
}

#[cfg(unix)]
fn selection_shapes() -> [(&'static str, Option<Option<&'static str>>); 4] {
    [
        ("none", None),
        ("no-session", Some(None)),
        ("matching", Some(Some("ssh-session"))),
        ("other", Some(Some("other-session"))),
    ]
}

/// A daemon restart restores the persisted descriptor as `Reconnecting`, and the runtime keeps
/// it there until a redial succeeds. The session is the same live target across that window,
/// so the inventory must keep it listed as running, attributed to its SSH project, for every
/// desktop selection shape. This fixture is the SSH-inventory case: a real `ssh:` project id
/// that is present in the enabled inventory, which the HTTP fixtures (non-`ssh:` project id)
/// and the removal test (absent inventory) do not both exercise.
#[cfg(unix)]
#[tokio::test]
async fn restored_reconnecting_ssh_session_is_listed_as_running_for_every_selection() {
    let (state, cache) = state_with_restored_ssh("ssh-session", "ssh:project-a");
    let projects = [ssh_project("ssh:project-a")];
    let mut rows_by_shape = Vec::new();
    for (shape, selection) in selection_shapes() {
        state.set_active_selection_opt(selection.map(|session_id| {
            RemoteActiveDesktopSelection {
                session_id: session_id.map(str::to_string),
                ..Default::default()
            }
        }));
        let sessions = get_active_running_sessions(&state, &cache, &projects).await;
        assert_eq!(
            sessions.len(),
            1,
            "{shape}: a restored Reconnecting SSH session must stay listed, got {sessions:?}"
        );
        let row = &sessions[0];
        assert_eq!(row.session_id, "ssh-session", "{shape}");
        assert!(
            row.running,
            "{shape}: a restored session must project as running"
        );
        assert_eq!(
            row.workspace_id.as_deref(),
            Some("ssh:project-a"),
            "{shape}"
        );
        assert_eq!(row.worktree_label.as_deref(), Some("api"), "{shape}");
        rows_by_shape.push((shape, row.title.clone(), row.workspace_id.clone()));
    }
    let (first_shape, first_title, first_workspace) = &rows_by_shape[0];
    for (shape, title, workspace) in &rows_by_shape[1..] {
        assert_eq!(
            (workspace, title),
            (first_workspace, first_title),
            "{shape}: the desktop selection changed the listed identity (see {first_shape})"
        );
    }
}

/// The widening is scoped to the two live states: an ended target leaves the inventory and
/// stops counting as a live registry entry for a desktop-published `running: false` tab.
/// Both answers are independent of the desktop selection, so this runs with none.
#[cfg(unix)]
#[tokio::test]
async fn ended_ssh_session_is_neither_listed_nor_registry_live() {
    let (state, cache) = state_with_restored_ssh("ssh-session", "ssh:project-a");
    let projects = [ssh_project("ssh:project-a")];
    assert!(published_session_is_registry_live(&state, "ssh-session").await);
    // The dial never answers, so the runtime cannot rewrite the state this test sets.
    state
        .terminal_service
        .remote()
        .entry_for_test("ssh-session")
        .unwrap()
        .state
        .lock()
        .details
        .state = crate::terminal::remote::RemoteConnectionState::Expired;
    assert!(
        !published_session_is_registry_live(&state, "ssh-session").await,
        "an ended SSH target must not keep a published `running: false` tab alive"
    );
    let sessions = get_active_running_sessions(&state, &cache, &projects).await;
    assert!(
        sessions.is_empty(),
        "an ended SSH session must leave the inventory, got {sessions:?}"
    );
}

#[tokio::test]
async fn remote_sessions_use_the_desktop_tab_label_as_the_title() {
    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(TerminalOutputHub::default());
    let terminal_service = Arc::new(TerminalService::new(Arc::clone(&pty), Arc::clone(&hub)));
    let registry = WorkspaceRegistry::new();
    let state = RemoteGatewayState::new(Arc::clone(&terminal_service), registry.clone());

    let shell = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
    let (session_id, mut rx) = pty
        .spawn(portable_pty::CommandBuilder::new(shell), 80, 24)
        .expect("spawn session");
    hub.register_session(&session_id);
    let session_id_clone = session_id.clone();
    let hub_clone = Arc::clone(&hub);
    tokio::spawn(async move {
        while let Some(chunk) = rx.recv().await {
            hub_clone.publish(&session_id_clone, chunk);
        }
    });

    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("default".to_string()),
        session_id: Some(session_id.clone()),
        terminal_tabs: vec![RemoteTerminalTabInfo {
            id: "tab-1".to_string(),
            label: "api server".to_string(),
            activity_state: None,
            agent_type: None,
            worktree_slug: None,
            worktree_label: None,
            session_id: Some(session_id.clone()),
            ..Default::default()
        }],
        ..Default::default()
    });

    let cache = WorkspaceSnapshotCache::build(&registry);
    let sessions = get_active_running_sessions(&state, &cache, &[]).await;

    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, session_id);
    assert_eq!(sessions[0].title, Some("api server".to_string()));

    // A session that is not a desktop tab gets no invented name, so the phone keeps numbering it.
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("default".to_string()),
        terminal_tabs: vec![RemoteTerminalTabInfo {
            id: "tab-2".to_string(),
            label: "someone else".to_string(),
            activity_state: None,
            agent_type: None,
            worktree_slug: None,
            worktree_label: None,
            session_id: Some("not-this-session".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    });
    let sessions = get_active_running_sessions(&state, &cache, &[]).await;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].title, None);

    pty.close_session(&session_id)
        .await
        .expect("close fixture PTY");
}

#[test]
fn agent_history_query_accepts_before_as_the_cursor() {
    let query: AgentHistoryQuery =
        serde_json::from_value(serde_json::json!({ "before": 1712, "limit": 200 }))
            .expect("before must deserialize");
    assert_eq!(query.cursor, Some(1712));
    let query: AgentHistoryQuery = serde_json::from_value(serde_json::json!({ "cursor": 900 }))
        .expect("cursor still deserializes");
    assert_eq!(query.cursor, Some(900));
}

/// Starting the gateway in `Loopback`-equivalent (`Off`-free, no
/// external interface requested) mode with an OS-assigned port (0) must
/// bind loopback only, never the wildcard address `0.0.0.0`.
#[tokio::test]
async fn test_listener_bind_loopback() {
    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(TerminalOutputHub::default());
    let terminal_service = Arc::new(TerminalService::new(Arc::clone(&pty), Arc::clone(&hub)));
    let registry = WorkspaceRegistry::new();

    // Scenario 1: the external-interface resolver errors (e.g. "no LAN
    // interface available"). Startup must fail rather than silently
    // widening the loopback bind to 0.0.0.0.
    struct NoExternalInterfaceResolver;
    impl crate::remote::state::InterfaceResolver for NoExternalInterfaceResolver {
        fn local_network_address(&self) -> Result<std::net::Ipv4Addr, String> {
            Err("no active local network IPv4 interface found".into())
        }
        fn tailscale_address(&self) -> Result<std::net::Ipv4Addr, String> {
            Err("no active Tailscale IPv4 interface found".into())
        }
    }

    let state_no_external = Arc::new(RemoteGatewayState::new(
        Arc::clone(&terminal_service),
        registry.clone(),
    ));
    {
        let mut config = state_no_external.config.write();
        config.mode = RemoteNetworkMode::LocalNetwork;
        config.port = 0;
    }
    let result = start_remote_server_with_resolver(
        Arc::clone(&state_no_external),
        Arc::new(NoExternalInterfaceResolver),
    )
    .await;
    assert!(result.is_err(), "expected resolver error to propagate");
    assert!(
        !*state_no_external.is_running.read(),
        "failed startup must not leave the gateway marked as running"
    );

    // Scenario 2: the external-interface resolver succeeds. The primary
    // (loopback) listener returned to the caller must still be bound to
    // 127.0.0.1 with an OS-assigned port, never 0.0.0.0.
    struct LoopbackOnlyResolver;
    impl crate::remote::state::InterfaceResolver for LoopbackOnlyResolver {
        fn local_network_address(&self) -> Result<std::net::Ipv4Addr, String> {
            Ok(std::net::Ipv4Addr::new(127, 0, 0, 1))
        }
        fn tailscale_address(&self) -> Result<std::net::Ipv4Addr, String> {
            Err("no active Tailscale IPv4 interface found".into())
        }
    }

    let state = Arc::new(RemoteGatewayState::new(
        Arc::clone(&terminal_service),
        registry.clone(),
    ));
    {
        let mut config = state.config.write();
        config.mode = RemoteNetworkMode::LocalNetwork;
        config.port = 0;
    }

    let (handle, local_addr) =
        start_remote_server_with_resolver(Arc::clone(&state), Arc::new(LoopbackOnlyResolver))
            .await
            .expect("server should start with a loopback-resolving resolver");

    assert!(
        local_addr.ip().is_loopback(),
        "primary listener must bind a loopback address, got {}",
        local_addr.ip()
    );
    assert_ne!(
        local_addr.ip(),
        std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
        "primary listener must never bind the wildcard address 0.0.0.0"
    );

    handle.stop();
}

/// Push subscribe/unsubscribe endpoints must require a valid Bearer
/// device token, matching every other authenticated remote route, and
/// must reject unauthenticated requests with 401 rather than silently
/// registering/removing push subscriptions.
#[tokio::test]
async fn test_push_auth() {
    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(TerminalOutputHub::default());
    let terminal_service = Arc::new(TerminalService::new(Arc::clone(&pty), Arc::clone(&hub)));
    let registry = WorkspaceRegistry::new();
    let state = Arc::new(RemoteGatewayState::new(
        Arc::clone(&terminal_service),
        registry.clone(),
    ));

    let subscribe_result = push_subscribe(
        State(Arc::clone(&state)),
        HeaderMap::new(),
        Json(crate::remote::push::PushSubscribeRequest {
            endpoint: "https://fcm.googleapis.com/fcm/send/unauth".to_string(),
            keys: crate::remote::push::PushSubscriptionKeys {
                p256dh: "p256dh-key".to_string(),
                auth: "auth-key".to_string(),
            },
            phone_needs_input: true,
            phone_finished_mode: crate::remote::push::FinishedMode::LongTurns,
        }),
    )
    .await;
    let (status, _) = subscribe_result.expect_err("unauthenticated subscribe must be rejected");
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let unsubscribe_result = push_unsubscribe(
        State(Arc::clone(&state)),
        HeaderMap::new(),
        Json(PushUnsubscribeRequest {
            endpoint: "https://fcm.googleapis.com/fcm/send/unauth".to_string(),
        }),
    )
    .await;
    let (status, _) =
        unsubscribe_result.expect_err("unauthenticated unsubscribe must be rejected");
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    assert!(
        state.push.store.list_subscriptions().is_empty(),
        "unauthenticated request must not have registered a subscription"
    );
}

/// The relay forwards only `/api/v1/*`, so each push route must answer there with the same
/// handler and auth as its `/api/push/*` alias, never the router's 404.
#[tokio::test]
async fn push_routes_answer_under_api_v1_like_their_aliases() {
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
    ));
    let code = state
        .auth_manager
        .create_pairing_code(crate::remote::auth::DevicePermission::Control);
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&code, "PushRouteClient")
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn({
        let router = create_remote_router(Arc::clone(&state));
        async move { axum::serve(listener, router).await.unwrap() }
    });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let endpoint = "https://fcm.googleapis.com/fcm/send/route-test";
    let routes = [
        ("vapid-public-key", None, StatusCode::OK),
        (
            "subscribe",
            Some(serde_json::json!({
                "endpoint": endpoint,
                "keys": { "p256dh": "p256dh-key", "auth": "auth-key" },
            })),
            StatusCode::NO_CONTENT,
        ),
        (
            "preferences",
            Some(serde_json::json!({ "phoneNeedsInput": false })),
            StatusCode::NO_CONTENT,
        ),
        (
            "unsubscribe",
            Some(serde_json::json!({ "endpoint": endpoint })),
            StatusCode::NO_CONTENT,
        ),
    ];
    for prefix in ["/api/v1/push", "/api/push"] {
        for (route, body, authorized) in &routes {
            let path = format!("{prefix}/{route}");
            let request = |bearer: Option<&str>| {
                let url = format!("http://{addr}{path}");
                let mut request = match body {
                    Some(body) => http.post(url).json(body),
                    None => http.get(url),
                };
                if let Some(bearer) = bearer {
                    request = request.bearer_auth(bearer);
                }
                request.send()
            };
            let anonymous = request(None).await.unwrap().status();
            assert_eq!(
                anonymous,
                StatusCode::UNAUTHORIZED,
                "{path} without a token"
            );
            let paired = request(Some(&token)).await.unwrap().status();
            assert_eq!(paired, *authorized, "{path} with a paired token");
        }
    }

    server.abort();
}

/// Mute and panel presence are owner controls: they need a paired token, mute needs
/// Control, a malformed ref is refused, and the mute lands in the push store.
#[tokio::test]
async fn session_mute_and_panel_presence_routes_are_authenticated_and_effective() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(RemoteGatewayState::new_with_paths(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
        Some(dir.path().join("remote-config.json")),
        Some(dir.path().join("remote-auth.json")),
    ));
    let pair = |permission| {
        let code = state.auth_manager.create_pairing_code(permission);
        state
            .auth_manager
            .exchange_pairing_code(&code, "Phone")
            .unwrap()
    };
    let (control, _) = pair(crate::remote::auth::DevicePermission::Control);
    let (view, _) = pair(crate::remote::auth::DevicePermission::View);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn({
        let router = create_remote_router(Arc::clone(&state));
        async move { axum::serve(listener, router).await.unwrap() }
    });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let post = |path: &'static str, bearer: Option<&str>, body: serde_json::Value| {
        let mut request = http
            .post(format!("http://{addr}/api/v1/push/{path}"))
            .json(&body);
        if let Some(bearer) = bearer {
            request = request.bearer_auth(bearer);
        }
        async move { request.send().await.unwrap().status() }
    };
    let mute = serde_json::json!({"sessionRef": "mac:s1", "muted": true});

    assert_eq!(
        post("session-mute", None, mute.clone()).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post("session-mute", Some(view.as_str()), mute.clone()).await,
        StatusCode::FORBIDDEN
    );
    assert!(
        !state.push.store.is_session_muted("mac:s1"),
        "a View device cannot mute"
    );
    assert_eq!(
        post(
            "session-mute",
            Some(control.as_str()),
            serde_json::json!({"sessionRef": "nocolon", "muted": true})
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post("session-mute", Some(control.as_str()), mute).await,
        StatusCode::NO_CONTENT
    );
    assert!(state.push.store.is_session_muted("mac:s1"));
    assert_eq!(
        post(
            "session-mute",
            Some(control.as_str()),
            serde_json::json!({"sessionRef": "mac:s1", "muted": false})
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert!(!state.push.store.is_session_muted("mac:s1"));

    let shown = serde_json::json!({"visible": true});
    assert_eq!(
        post("panel-presence", None, shown.clone()).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(!state.panel_shown(std::time::Instant::now()));
    assert_eq!(
        post("panel-presence", Some(control.as_str()), shown).await,
        StatusCode::NO_CONTENT
    );
    assert!(
        state.panel_shown(std::time::Instant::now()),
        "the report holds pushes back"
    );
    assert_eq!(
        post(
            "panel-presence",
            Some(control.as_str()),
            serde_json::json!({"visible": false})
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert!(!state.panel_shown(std::time::Instant::now()));

    server.abort();
}

#[tokio::test]
async fn test_headless_auto_spawns_default_shell() {
    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(TerminalOutputHub::default());
    let terminal_service = Arc::new(TerminalService::new(Arc::clone(&pty), Arc::clone(&hub)));
    let registry = WorkspaceRegistry::new();
    let state = Arc::new(RemoteGatewayState::new(
        Arc::clone(&terminal_service),
        registry.clone(),
    ));

    let code = state
        .auth_manager
        .create_pairing_code(crate::remote::auth::DevicePermission::Control);
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&code, "HeadlessClient")
        .unwrap();

    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );

    assert!(state.active_selection.read().is_none());
    assert!(state.terminal_service.list_sessions().is_empty());

    let res = get_workspace_state(State(Arc::clone(&state)), headers.clone())
        .await
        .expect("get_workspace_state succeeds");
    let ws_state = res.0;

    let session_id = ws_state
        .active_context
        .session_id
        .expect("session_id populated");
    assert_eq!(ws_state.active_context.terminal_tabs.len(), 1);
    assert_eq!(ws_state.active_context.terminal_tabs[0].id, session_id);
    assert_eq!(ws_state.active_context.terminal_tabs[0].label, "Terminal");

    assert_eq!(ws_state.sessions.len(), 1);
    let s = &ws_state.sessions[0];
    assert_eq!(s.session_id, session_id);
    assert_eq!(s.title.as_deref(), Some("Terminal"));
    assert_eq!(s.worktree_label.as_deref(), Some("default"));
    assert!(s.running);

    let _ = terminal_service.close_session(&session_id).await;
}

#[tokio::test]
async fn workspace_state_names_an_unnamed_pane_by_the_daemon_sighted_agent() {
    // Given the desktop published panes without an agent name, when the daemon has sighted
    // `claude` in one pane and seen it leave another, then the phone gets `claude` for the
    // first only; a name the desktop published itself is kept while the agent runs and
    // dropped once the daemon saw it exit.
    let root = tempfile::tempdir().unwrap();
    let server = crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("data/config")),
        Some(root.path().join("data/auth")),
    );
    let state = server.remote_state().clone();
    let pin = state
        .auth_manager
        .create_scoped_pairing_code(DevicePermission::Control, DeviceAccessScope::Machine)
        .unwrap();
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&pin, "agent-name")
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    let hub = state
        .machine_services
        .as_ref()
        .expect("daemon services")
        .sessions
        .agent_state_hub();
    for (session_id, origin) in [
        (
            "pty-observed",
            crate::daemon::protocol::AgentStateOrigin::ProcessObserved,
        ),
        (
            "pty-released",
            crate::daemon::protocol::AgentStateOrigin::ProcessReleased,
        ),
        (
            "pty-named",
            crate::daemon::protocol::AgentStateOrigin::ProcessObserved,
        ),
        (
            "pty-exited",
            crate::daemon::protocol::AgentStateOrigin::ProcessReleased,
        ),
    ] {
        hub.publish_canonical(crate::daemon::agent_state::AgentState {
            session_id: session_id.into(),
            state: "idle".into(),
            agent: Some("claude".into()),
            provider_session: None,
            detail: None,
            origin,
            outcome: None,
            kind: None,
        });
    }
    let selection: RemoteActiveDesktopSelection = serde_json::from_value(serde_json::json!({
        "workspaceId": "default",
        "terminalTabs": [
            { "id": "tab-observed", "label": "Claude Code", "sessionId": "pty-observed" },
            { "id": "tab-released", "label": "zsh", "sessionId": "pty-released" },
            {
                "id": "tab-named",
                "label": "codex",
                "sessionId": "pty-named",
                "agentType": "codex"
            },
            {
                "id": "tab-exited",
                "label": "Claude Code",
                "sessionId": "pty-exited",
                "agentType": "claude"
            }
        ]
    }))
    .expect("publication decodes");
    state.set_active_selection(selection);

    let workspace = get_workspace_state(State(Arc::clone(&state)), headers)
        .await
        .expect("workspace state")
        .0;
    let agent_of = |tab_id: &str| {
        workspace
            .active_context
            .terminal_tabs
            .iter()
            .find(|tab| tab.id == tab_id)
            .unwrap_or_else(|| panic!("{tab_id} is listed"))
            .agent_type
            .clone()
    };
    assert_eq!(agent_of("tab-observed").as_deref(), Some("claude"));
    assert_eq!(agent_of("tab-released"), None);
    assert_eq!(agent_of("tab-named").as_deref(), Some("codex"));
    assert_eq!(agent_of("tab-exited"), None);
    drop(state);
    drop(server);
}

#[tokio::test]
async fn workspace_state_carries_exited_publication_and_live_registry_wins() {
    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(TerminalOutputHub::default());
    let terminal_service = Arc::new(TerminalService::new(Arc::clone(&pty), Arc::clone(&hub)));
    let state = Arc::new(RemoteGatewayState::new(
        Arc::clone(&terminal_service),
        WorkspaceRegistry::new(),
    ));
    let code = state
        .auth_manager
        .create_pairing_code(crate::remote::auth::DevicePermission::Control);
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&code, "ExitedPublication")
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );

    let (live_id, _rx) = terminal_service.spawn_shell(80, 24).expect("live shell");
    let live_selection: RemoteActiveDesktopSelection =
        serde_json::from_value(serde_json::json!({
            "workspaceId": "default",
            "sessionId": live_id,
            "terminalTabs": [{
                "id": "tab-live",
                "label": "claude",
                "sessionId": live_id,
                "agentType": "claude",
                "running": false,
                "providerSession": { "key": "session_id", "id": "prov-live" }
            }]
        }))
        .expect("live publication decodes");
    state.set_active_selection(live_selection);
    let live = get_workspace_state(State(Arc::clone(&state)), headers.clone())
        .await
        .expect("live workspace state")
        .0;
    let live_row = live
        .sessions
        .iter()
        .find(|row| row.session_id == live_id)
        .expect("registry-live session is listed");
    assert!(live_row.running, "a live registry session stays running");
    let live_tab = live
        .active_context
        .terminal_tabs
        .iter()
        .find(|tab| tab.session_id.as_deref() == Some(live_id.as_str()))
        .expect("live tab");
    assert_eq!(
        live_tab.running, None,
        "desktop cannot publish a live backend as exited"
    );
    let _ = terminal_service.close_session(&live_id).await;

    let gone = "pty-gone";
    let exited_selection: RemoteActiveDesktopSelection =
        serde_json::from_value(serde_json::json!({
            "workspaceId": "default",
            "sessionId": gone,
            "terminalTabs": [{
                "id": "tab-gone",
                "label": "claude",
                "sessionId": gone,
                "agentType": "claude",
                "running": false,
                "providerSession": { "key": "session_id", "id": "prov-exited" }
            }]
        }))
        .expect("exited publication decodes");
    assert_eq!(exited_selection.terminal_tabs[0].running, Some(false));
    state.set_active_selection(exited_selection);
    let exited = get_workspace_state(State(Arc::clone(&state)), headers)
        .await
        .expect("exited workspace state")
        .0;
    let row = exited
        .sessions
        .iter()
        .find(|row| row.session_id == gone)
        .expect("absent published session is synthesized");
    assert!(
        !row.running,
        "an absent published session keeps running false"
    );
    let tab = &exited.active_context.terminal_tabs[0];
    assert_eq!(tab.running, Some(false));
    assert_eq!(
        tab.provider_session
            .as_ref()
            .map(|provider| provider.id.as_str()),
        Some("prov-exited")
    );
}

#[tokio::test]
async fn test_spawn_shell_method() {
    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(TerminalOutputHub::default());
    let terminal_service = TerminalService::new(pty, hub);

    let (session_id, _rx) = terminal_service
        .spawn_shell(80, 24)
        .expect("spawn_shell succeeds");
    assert!(terminal_service.list_sessions().contains(&session_id));
    let _ = terminal_service.close_session(&session_id).await;
}

#[tokio::test]
async fn test_active_session_focus_watcher_ignores_transient_none() {
    let (tx, rx) = tokio::sync::watch::channel(Some("target-session".to_string()));
    let (close_tx, mut close_rx) = tokio::sync::mpsc::unbounded_channel();

    let watcher = tokio::spawn(async move {
        watch_active_session_focus(rx, "target-session", move || {
            let _ = close_tx.send(());
        })
        .await;
    });

    // (a) send None -> the close signal must NOT fire within the test window
    tx.send(None).expect("send None");

    let test_window = std::time::Duration::from_millis(50);
    let fired = tokio::time::timeout(test_window, close_rx.recv()).await;
    assert!(
        fired.is_err(),
        "close signal must NOT fire within the test window on transient None, but received: {:?}",
        fired
    );
    assert!(
        !watcher.is_finished(),
        "watcher task should remain active on transient None"
    );

    // (b) send Some(other) -> close signal fires
    tx.send(Some("other-session".to_string()))
        .expect("send other session");

    let fired =
        tokio::time::timeout(std::time::Duration::from_millis(500), close_rx.recv()).await;
    assert_eq!(
        fired,
        Ok(Some(())),
        "close signal must fire when focus changes to a different session"
    );

    let _ = watcher.await;
}

#[tokio::test]
async fn test_workspace_worktrees_scoped_request_and_not_found() {
    let root = tempfile::tempdir().unwrap();
    let repo_a = root.path().join("repo_a");
    std::fs::create_dir(&repo_a).unwrap();
    crate::worktree::run_git(&repo_a, &["init", "--quiet"]).unwrap();
    crate::worktree::run_git(
        &repo_a,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ],
    )
    .unwrap();

    let repo_b = root.path().join("repo_b");
    std::fs::create_dir(&repo_b).unwrap();
    crate::worktree::run_git(&repo_b, &["init", "--quiet"]).unwrap();
    crate::worktree::run_git(
        &repo_b,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ],
    )
    .unwrap();

    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(TerminalOutputHub::default());
    let terminal_service = Arc::new(TerminalService::new(Arc::clone(&pty), Arc::clone(&hub)));
    let registry = WorkspaceRegistry::new();
    registry.register("workspace-a", &repo_a).unwrap();
    registry.register("workspace-b", &repo_b).unwrap();

    let mgr_b = registry.manager("workspace-b").unwrap();
    let wt_b_path = mgr_b.worktree_path_for("workspace-b", "feat-b").unwrap();
    mgr_b
        .create_worktree(crate::worktree::CreateWorktreeOptions {
            ws_id: "workspace-b".into(),
            slug: "feat-b".into(),
            path: wt_b_path.clone(),
            base_ref: None,
        })
        .unwrap();

    let state = Arc::new(RemoteGatewayState::new(
        Arc::clone(&terminal_service),
        registry.clone(),
    ));

    // Set active desktop selection to workspace-a
    *state.active_selection.write() = Some(RemoteActiveDesktopSelection {
        workspace_id: Some("workspace-a".to_string()),
        attention_inventory: Vec::new(),
        session_attention: Vec::new(),
        worktree_slug: None,
        worktree_label: None,
        session_id: None,
        tab_id: None,
        terminal_tabs: Vec::new(),
    });

    let code = state
        .auth_manager
        .create_pairing_code(crate::remote::auth::DevicePermission::Control);
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&code, "Client")
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let router = create_remote_router(Arc::clone(&state));
    let task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();

    // 1. Request worktrees for workspace-b when active is workspace-a
    let resp_b = client
        .get(format!(
            "http://{addr}/api/v1/workspace/worktrees?workspaceId=workspace-b"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_b.status(), reqwest::StatusCode::OK);

    let body_b = resp_b.bytes().await.unwrap();
    let json_b: serde_json::Value = serde_json::from_slice(&body_b).unwrap();
    let worktrees = json_b["worktrees"].as_array().expect("worktrees array");
    assert!(
        worktrees.iter().any(|wt| {
            wt["identity"]["slug"] == "feat-b"
                || wt["branch"] == "refs/heads/ferryx/workspace-b/feat-b"
                || wt["path"]
                    .as_str()
                    .is_some_and(|p: &str| p.contains("wt_b"))
        }),
        "expected workspace-b worktrees to contain feat-b, got: {json_b:?}"
    );
    assert!(
        !worktrees
            .iter()
            .any(|wt| wt["workspaceId"] == "workspace-a"),
        "expected no workspace-a worktrees in workspace-b response, got: {json_b:?}"
    );

    // 2. Request worktrees for unknown workspace -> must return structured 404
    let resp_unknown = client
        .get(format!(
            "http://{addr}/api/v1/workspace/worktrees?workspaceId=unknown-workspace"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_unknown.status(), reqwest::StatusCode::NOT_FOUND);

    let body_unknown = resp_unknown.bytes().await.unwrap();
    let envelope: crate::remote::machine_protocol::ErrorEnvelope =
        serde_json::from_slice(&body_unknown).unwrap();
    assert_eq!(envelope.error.code, "PROJECT_NOT_FOUND");
    assert!(!envelope.error.retryable);

    let _ = stop.send(());
    let _ = task.await;
}

#[tokio::test]
async fn test_worktree_list_failure_returns_structured_error_not_200_empty() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo_fail");
    std::fs::create_dir(&repo).unwrap();
    crate::worktree::run_git(&repo, &["init", "--quiet"]).unwrap();
    crate::worktree::run_git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ],
    )
    .unwrap();

    let registry = WorkspaceRegistry::new();
    registry.register("workspace-fail", &repo).unwrap();

    // Corrupt the git repo so manager.list_worktrees() fails. .git stays in place: a
    // removed .git turns the root into a plain folder, which lists no worktrees by design.
    std::fs::write(repo.join(".git").join("HEAD"), "not a ref\n").unwrap();

    let pty = Arc::new(crate::terminal::PtyManager::new());
    let hub = Arc::new(TerminalOutputHub::default());
    let terminal_service = Arc::new(TerminalService::new(pty, hub));
    let state = Arc::new(RemoteGatewayState::new(terminal_service, registry));
    {
        let mut conf = state.config.write();
        conf.mode = crate::remote::state::RemoteNetworkMode::LocalNetwork;
        conf.port = 0;
    }
    crate::remote::server::set_allow_insecure_direct(true);

    let code = state
        .auth_manager
        .create_pairing_code(crate::remote::auth::DevicePermission::Control);
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&code, "Client")
        .unwrap();

    let (handle, addr) = start_remote_server(Arc::clone(&state)).await.unwrap();

    let client = reqwest::Client::new();
    let resp = client
        .get(format!(
            "http://{addr}/api/v1/workspace/worktrees?workspaceId=workspace-fail"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();

    // Must NOT return HTTP 200 with empty array on discovery failure
    assert_ne!(
        resp.status(),
        reqwest::StatusCode::OK,
        "discovery failure must return non-success status, not 200 empty"
    );
    let status = resp.status();
    let body = resp.bytes().await.unwrap();
    let envelope: Result<crate::remote::machine_protocol::ErrorEnvelope, _> =
        serde_json::from_slice(&body);
    assert!(
        envelope.is_ok(),
        "expected structured error envelope on status {status}, got: {}",
        String::from_utf8_lossy(&body)
    );

    handle.stop();
}

#[tokio::test]
async fn test_r5_3_absent_scope_fails_closed_and_enforces_inventory() {
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
    ));
    let backend = Arc::new(ScopeProbeBackend::with_inventory(&[
        ("b-shared", "ws-shared", "main"),
        ("b-other-wt", "ws-shared", "feature"),
    ]));
    state.set_browser_backend(backend.clone());

    // Absent scope: must FAIL CLOSED (deny attachment)
    assert!(state.active_selection().is_none());
    let authorized = attachment_is_authorized(&state, "b-shared").await.unwrap();
    assert!(
        !authorized,
        "absent scope must fail closed, denying attachment"
    );

    // Set scope to ws-shared, main:
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws-shared".into()),
        worktree_slug: Some("main".into()),
        ..Default::default()
    });

    // b-shared matches both workspace_id and worktree_slug: authorized
    assert!(attachment_is_authorized(&state, "b-shared").await.unwrap());

    // b-other-wt has same workspace but different worktree: MUST BE DENIED
    assert!(
        !attachment_is_authorized(&state, "b-other-wt")
            .await
            .unwrap(),
        "different worktree must be denied"
    );
}

#[tokio::test]
async fn test_r5_4_scope_watch_terminates_socket_during_await() {
    use futures_util::StreamExt;

    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
    ));
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&pin, "scope-watch-device")
        .unwrap();

    let backend = Arc::new(ScopeProbeBackend::with_inventory(&[(
        "b-shared",
        "ws-shared",
        "main",
    )]));
    state.set_browser_backend(backend.clone());
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws-shared".into()),
        worktree_slug: Some("main".into()),
        ..Default::default()
    });

    let (addr, stop_tx, task) = spawn_browser_test_gateway(Arc::clone(&state)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let ticket = mint_browser_ticket(&client, addr, &token, "b-shared").await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/api/v1/browser/b-shared?ticket={ticket}"
    ))
    .await
    .expect("ws upgrade");

    let hello = ws.next().await.unwrap().unwrap().into_text().unwrap();
    assert!(hello.contains("browserHello"));

    // While the socket is awaiting events in its loop without incoming client traffic,
    // change active selection!
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws-shared".into()),
        worktree_slug: Some("other-branch".into()),
        ..Default::default()
    });

    // The socket MUST receive BrowserDriverRevoked due to scope change and terminate
    let revoked_msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("must receive revocation promptly on scope change")
        .expect("socket open")
        .unwrap()
        .into_text()
        .unwrap();
    assert!(revoked_msg.contains("desktop_scope_changed"));

    let _ = stop_tx.send(());
    let _ = task.await;
}

#[tokio::test]
async fn test_r5_14_writer_ordering_barrier_and_bounded_shutdown() {
    use futures_util::{SinkExt, StreamExt};

    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
    ));
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&pin, "barrier-device")
        .unwrap();

    let backend = Arc::new(ScopeProbeBackend::with_inventory(&[(
        "b-shared",
        "ws-shared",
        "main",
    )]));
    state.set_browser_backend(backend.clone());
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws-shared".into()),
        worktree_slug: Some("main".into()),
        ..Default::default()
    });

    let (addr, stop_tx, task) = spawn_browser_test_gateway(Arc::clone(&state)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let ticket = mint_browser_ticket(&client, addr, &token, "b-shared").await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/api/v1/browser/b-shared?ticket={ticket}"
    ))
    .await
    .expect("ws upgrade");

    let hello = ws.next().await.unwrap().unwrap().into_text().unwrap();
    assert!(hello.contains("browserHello"));

    // Ordering barrier: Send subscribe request
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "type": "browserSubscribe",
            "requestId": "r-barr",
            "viewerInstanceId": "v-barr",
            "options": { "format": "jpeg" }
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    // First message received MUST be browserSubscribed (never an unsynchronized raw frame)
    let sub_resp = ws.next().await.unwrap().unwrap();
    match sub_resp {
        tokio_tungstenite::tungstenite::Message::Text(text) => {
            let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(parsed["type"], "browserSubscribed");
        }
        tokio_tungstenite::tungstenite::Message::Binary(_) => {
            panic!("Subscribed-before-frame ordering barrier violated: received binary frame before subscription acknowledgement!");
        }
        other => panic!("Unexpected message: {:?}", other),
    }

    // Bounded drain followed by cancellation: Close client socket abruptly
    let _ = ws.close(None).await;

    // The gateway must tear down without blocking the writer task
    let _ = stop_tx.send(());
    let shutdown_res = tokio::time::timeout(Duration::from_secs(2), task).await;
    assert!(
        shutdown_res.is_ok(),
        "teardown must not hang awaiting blocked writer"
    );
}

#[tokio::test]
async fn test_r6_4_scope_change_interrupts_inline_dispatch_await() {
    use futures_util::{SinkExt, StreamExt};

    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
    ));
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, _) = state
        .auth_manager
        .exchange_pairing_code(&pin, "scope-interrupt-device")
        .unwrap();

    // Slow backend that hangs during snapshot execution
    struct SlowSnapshotBackend {
        inner: ScopeProbeBackend,
    }
    impl RemoteBrowserBackend for SlowSnapshotBackend {
        fn list_sessions<'a>(
            &'a self,
            scope: &'a DesktopScope,
        ) -> crate::remote::browser_backend::BoxFuture<
            'a,
            Result<
                Vec<crate::remote::browser_backend::RemoteBrowserSessionSummary>,
                RemoteBrowserError,
            >,
        > {
            self.inner.list_sessions(scope)
        }
        fn identify_session<'a>(
            &'a self,
            scope: &'a DesktopScope,
        ) -> crate::remote::browser_backend::BoxFuture<
            'a,
            Result<
                Option<crate::remote::browser_backend::RemoteBrowserSessionSummary>,
                RemoteBrowserError,
            >,
        > {
            self.inner.identify_session(scope)
        }
        fn get_state<'a>(
            &'a self,
            browser_id: &'a str,
            scope: &'a DesktopScope,
        ) -> crate::remote::browser_backend::BoxFuture<
            'a,
            Result<crate::remote::browser_backend::BrowserRemoteState, RemoteBrowserError>,
        > {
            self.inner.get_state(browser_id, scope)
        }
        fn execute_command(
            &self,
            _ctx: crate::remote::browser_backend::BrowserCommandContext,
        ) -> crate::remote::browser_backend::BoxFuture<
            '_,
            Result<crate::remote::browser_backend::BrowserCommandResult, RemoteBrowserError>,
        > {
            Box::pin(async move {
                // Hang awaiting until cancelled
                std::future::pending::<()>().await;
                Ok(crate::remote::browser_backend::BrowserCommandResult {
                    success: true,
                    value: None,
                })
            })
        }
        fn capabilities(
            &self,
        ) -> crate::remote::browser_backend::BoxFuture<
            '_,
            crate::remote::browser_backend::BrowserCapabilities,
        > {
            self.inner.capabilities()
        }
    }

    state.set_browser_backend(Arc::new(SlowSnapshotBackend {
        inner: ScopeProbeBackend::with_inventory(&[("b-interrupt", "ws-interrupt", "main")]),
    }));
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws-interrupt".into()),
        worktree_slug: Some("main".into()),
        ..Default::default()
    });

    let (addr, stop_tx, task) = spawn_browser_test_gateway(Arc::clone(&state)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let ticket = mint_browser_ticket(&client, addr, &token, "b-interrupt").await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/api/v1/browser/b-interrupt?ticket={ticket}"
    ))
    .await
    .expect("ws upgrade");

    let hello = ws.next().await.unwrap().unwrap().into_text().unwrap();
    assert!(hello.contains("browserHello"));

    // First subscribe
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "type": "browserSubscribe",
            "requestId": "r-sub",
            "viewerInstanceId": "v-1",
            "options": { "format": "jpeg" }
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    let sub_resp = ws.next().await.unwrap().unwrap().into_text().unwrap();
    assert!(sub_resp.contains("browserSubscribed"));

    // Now send snapshot which hangs in execute_command
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({
            "type": "browserSnapshot",
            "requestId": "snap-hang",
            "browserId": "b-interrupt"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    // While snapshot is hanging in dispatch_raw_text, change scope!
    tokio::time::sleep(Duration::from_millis(50)).await;
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws-interrupt".into()),
        worktree_slug: Some("different-branch".into()),
        ..Default::default()
    });

    // Scope watcher must interrupt inline await and revoke immediately
    let revoked_msg = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .expect("Scope change must interrupt inline backend await promptly")
        .expect("socket open")
        .unwrap()
        .into_text()
        .unwrap();
    assert!(revoked_msg.contains("desktop_scope_changed"));

    let _ = stop_tx.send(());
    let _ = task.await;
}

#[tokio::test]
#[cfg(unix)]
async fn test_machine_terminal_input_throttled_under_saturation_preserves_order() {
    use futures_util::SinkExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message;

    let fixture = machine_input_fixture::Fixture::new().await;
    let session = fixture.create().await;
    let id = session["target"]["sessionId"].as_str().unwrap();
    let mut socket = fixture.attach(&session).await;

    let path = fixture.root.path().join("throttle.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let script = r#"use IO::Socket::UNIX; my $s=IO::Socket::UNIX->new(Peer=>$ARGV[0]) or die $!; $s->autoflush(1); print $s pack('L<',$$); read($s,my $go,1)==1 or die; while (1) { my $n=sysread(STDIN,my $b,4096); $n or die; print $s $b; last if index($b,'!')>=0; }"#;
    let command = format!(
        "stty raw -echo; exec /usr/bin/perl -e '{}' '{}'\r",
        script.replace('\'', "'\\''"),
        path.display()
    );
    socket
        .send(Message::Binary(command.into_bytes().into()))
        .await
        .unwrap();

    let (mut control, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let pid = control.read_u32_le().await.unwrap();
    drop(listener);
    let _ = std::fs::remove_file(&path);

    let pty = fixture.owner.terminal_service().get_session(id).unwrap();
    assert_eq!(pty.pid(), Some(pid));

    let fd = pty.raw_master_fd().unwrap();
    let fill = [b'x'; 65536];
    loop {
        // SAFETY: fill is a valid local slice, fd is owned by active pty.
        let n = unsafe { libc::write(fd, fill.as_ptr().cast(), fill.len()) };
        if n < 0 {
            assert_eq!(
                std::io::Error::last_os_error().kind(),
                std::io::ErrorKind::WouldBlock
            );
            break;
        }
    }

    let mut observation = machine_input_probe::Observation::register(id);

    // F1 is popped by receiver and enters pending PTY write (kernel WouldBlock).
    socket
        .send(Message::Binary(b"F1:FIRST\n".to_vec().into()))
        .await
        .unwrap();
    // F2 fills the 1-slot channel queue.
    socket
        .send(Message::Binary(b"F2:SECOND\n".to_vec().into()))
        .await
        .unwrap();
    // F3 begins in-flight send, saturating the writer and triggering queue_full.
    socket
        .send(Message::Binary(b"F3:THIRD\n".to_vec().into()))
        .await
        .unwrap();

    tokio::time::timeout(
        Duration::from_secs(3),
        observation.0.wait_for(|p| p.queue_full),
    )
    .await
    .expect("queue must become full")
    .unwrap();

    // One further frame sent under saturation: backpressure must keep socket open.
    socket
        .send(Message::Binary(b"F4:FOURTH\n".to_vec().into()))
        .await
        .unwrap();

    // Unblock the slow consumer.
    control.write_all(&[1]).await.unwrap();
    socket
        .send(Message::Binary(b"!\n".to_vec().into()))
        .await
        .unwrap();

    let mut delivered = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(10), control.read(&mut chunk))
            .await
            .expect("drain must not time out")
            .expect("read chunk");
        assert!(n > 0, "control closed before delivering terminator");
        delivered.extend_from_slice(&chunk[..n]);
        if delivered.contains(&b'!') {
            break;
        }
    }

    let text = String::from_utf8_lossy(&delivered);
    let pos1 = text.find("F1:FIRST").expect("F1 must be delivered");
    let pos2 = text.find("F2:SECOND").expect("F2 must be delivered");
    let pos3 = text.find("F3:THIRD").expect("F3 must be delivered");
    let pos4 = text.find("F4:FOURTH").expect("F4 must be delivered");
    assert!(pos1 < pos2, "F1 must arrive before F2");
    assert!(pos2 < pos3, "F2 must arrive before F3");
    assert!(pos3 < pos4, "F3 must arrive before F4");

    // Assert the connection stayed open and healthy after saturation.
    socket
        .send(Message::Ping(vec![1, 2, 3].into()))
        .await
        .expect("socket must stay open after saturation");
    let _ = socket.close(None).await;

    fixture.cleanup().await;
}

#[tokio::test]
async fn test_machine_terminal_client_close_acknowledges_and_preserves_pty() {
    use futures_util::{FutureExt, SinkExt};
    use tokio_tungstenite::tungstenite::Message;

    let fixture = machine_input_fixture::Fixture::new().await;
    let session = fixture.create().await;
    let id = session["target"]["sessionId"].as_str().unwrap().to_owned();
    let mut socket = fixture.attach(&session).await;

    let test_body = async {
        // Drive initial command into the PTY with bounded timeout.
        tokio::time::timeout(
            Duration::from_secs(5),
            socket.send(Message::Binary(b"echo MACHINE_WS_ALIVE\n".to_vec().into())),
        )
        .await
        .expect("send command timed out")
        .expect("send command failed");

        // Client initiates close with clean normal code 1000.
        tokio::time::timeout(
            Duration::from_secs(5),
            socket.close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                code:
                    tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal,
                reason: "client clean close".into(),
            })),
        )
        .await
        .expect("client close timed out")
        .expect("client close send failed");

        // Server must acknowledge with a Close frame before terminating the socket.
        let mut observed_ack = false;
        let mut ack_code = None;
        let mut drain_error = None;
        let drain = async {
            while let Some(msg) = socket.next().await {
                match msg {
                    Ok(Message::Close(frame)) => {
                        observed_ack = true;
                        ack_code = frame.map(|f| u16::from(f.code));
                        break;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        drain_error = Some(err);
                        break;
                    }
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .expect("close acknowledgement must arrive within bounded timeout");

        assert!(
            observed_ack,
            "gateway must send close acknowledgement frame; socket drain error: {:?}",
            drain_error
        );
        assert_eq!(
            ack_code,
            Some(1000),
            "ack close code must match client frame"
        );

        // PTY session must remain running and registered on the daemon service.
        let pty = fixture.owner.terminal_service().get_session(&id);
        assert!(
            pty.is_some(),
            "PTY session must survive client socket close"
        );
        let pty = pty.unwrap();
        assert!(
            !pty.is_reaped(),
            "PTY process must not be reaped by socket close"
        );
    };

    let result = std::panic::AssertUnwindSafe(test_body).catch_unwind().await;
    let cleanup_result = std::panic::AssertUnwindSafe(fixture.cleanup())
        .catch_unwind()
        .await;
    if let Err(payload) = result {
        if let Err(cleanup_err) = cleanup_result {
            eprintln!("test panicked and cleanup also panicked: {:?}", cleanup_err);
        }
        std::panic::resume_unwind(payload);
    }
    if let Err(cleanup_err) = cleanup_result {
        std::panic::resume_unwind(cleanup_err);
    }
}

#[tokio::test]
#[cfg(unix)]
async fn test_machine_terminal_client_close_under_saturation_acknowledges() {
    use futures_util::SinkExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message;

    let fixture = machine_input_fixture::Fixture::new().await;
    let session = fixture.create().await;
    let id = session["target"]["sessionId"].as_str().unwrap().to_owned();
    let mut socket = fixture.attach(&session).await;

    let path = fixture.root.path().join("close_throttle.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let script = r#"use IO::Socket::UNIX; my $s=IO::Socket::UNIX->new(Peer=>$ARGV[0]) or die $!; $s->autoflush(1); print $s pack('L<',$$); read($s,my $go,1)==1 or die; while (1) { my $n=sysread(STDIN,my $b,4096); $n or die; print $s $b; last if index($b,'!')>=0; }"#;
    let command = format!(
        "stty raw -echo; exec /usr/bin/perl -e '{}' '{}'\r",
        script.replace('\'', "'\\''"),
        path.display()
    );
    socket
        .send(Message::Binary(command.into_bytes().into()))
        .await
        .unwrap();

    let (mut control, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let _pid = control.read_u32_le().await.unwrap();
    drop(listener);
    let _ = std::fs::remove_file(&path);

    let pty = fixture.owner.terminal_service().get_session(&id).unwrap();
    let fd = pty.raw_master_fd().unwrap();
    let fill = [b'x'; 65536];
    loop {
        let n = unsafe { libc::write(fd, fill.as_ptr().cast(), fill.len()) };
        if n < 0 {
            assert_eq!(
                std::io::Error::last_os_error().kind(),
                std::io::ErrorKind::WouldBlock
            );
            break;
        }
    }

    let mut observation = machine_input_probe::Observation::register(&id);

    // Saturate input buffer
    socket
        .send(Message::Binary(b"S1\n".to_vec().into()))
        .await
        .unwrap();
    socket
        .send(Message::Binary(b"S2\n".to_vec().into()))
        .await
        .unwrap();
    socket
        .send(Message::Binary(b"S3\n".to_vec().into()))
        .await
        .unwrap();

    tokio::time::timeout(
        Duration::from_secs(3),
        observation.0.wait_for(|p| p.queue_full),
    )
    .await
    .expect("queue must become full")
    .unwrap();

    // Client initiates close while reader lookahead is active
    socket
        .close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
            code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal,
            reason: "saturated clean close".into(),
        }))
        .await
        .unwrap();

    // Release slow consumer
    control.write_all(&[1]).await.unwrap();

    let mut observed_ack = false;
    let mut ack_code = None;
    let drain = async {
        while let Some(msg) = socket.next().await {
            match msg {
                Ok(Message::Close(frame)) => {
                    observed_ack = true;
                    ack_code = frame.map(|f| u16::from(f.code));
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), drain)
        .await
        .expect("close acknowledgement must arrive within bounded timeout");

    let reaped = pty.is_reaped();
    fixture.cleanup().await;
    assert!(
        observed_ack,
        "gateway must send close acknowledgement frame under saturation"
    );
    assert_eq!(
        ack_code,
        Some(1000),
        "ack close code must match client frame"
    );

    // PTY must survive
    assert!(
        !reaped,
        "PTY process must not be reaped by saturated socket close"
    );
}

#[test]
fn test_a_stored_host_record_deserializes_into_ssh_host() {
    // The real store writes the host with camelCase enum values (`source: "config"`,
    // `authMethod: "agent"`). If those stopped matching SshHost's serde names, the remote
    // branch would fail closed and every remote session would silently 404, so the
    // conversion is pinned here against the exact shape the store holds.
    let host_json = serde_json::json!({
        "authMethod": "agent",
        "hostname": "100.91.254.71",
        "id": "ssh-omarchy",
        "label": "omarchy",
        "source": "config",
        "username": "indo"
    });
    let host: crate::ssh::SshHost =
        serde_json::from_value(host_json).expect("stored host must deserialize");
    assert_eq!(host.hostname, "100.91.254.71");
    assert_eq!(host.username.as_deref(), Some("indo"));
    assert_eq!(host.id, "ssh-omarchy");
}

#[tokio::test]
async fn test_agent_history_falls_through_to_the_remote_branch_and_degrades_quietly() {
    // A session the daemon knows, whose cwd has no local transcript, is the case the remote
    // branch exists for. Without machine services there is no paired-host store to consult, so
    // the route must answer a quiet 404 rather than a 500: the client renders its empty state,
    // and a deployment that cannot reach a host must not look like a broken gateway.
    let home = std::env::temp_dir().join(format!(
        "ferryx-agent-remote-miss-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(home.join(".omo").join("agent").join("sessions"))
        .expect("create sessions root");

    let ferryx_session_id = "b6a4d1c9-2e77-4f3a-9c58-0d5a7e91b204";
    let backend = Arc::new(CwdStubBackend {
        session_id: ferryx_session_id.to_string(),
        cwd: std::path::PathBuf::from("/nonexistent/paired/host/project"),
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        backend,
        WorkspaceRegistry::new(),
    ));
    *state.agent_history_home.write() = Some(home.clone());
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, _device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "agent-remote-miss-device")
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = create_remote_router(Arc::clone(&state));
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await
            .unwrap();
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = client
        .get(format!(
            "http://{addr}/api/v1/agent-history/{ferryx_session_id}?limit=50"
        ))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("request must complete");

    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "a missing remote transcript is a quiet not-found, never a 500"
    );
    let body: serde_json::Value = response.json().await.expect("json body");
    assert_eq!(body["error"].as_str(), Some("TRANSCRIPT_NOT_FOUND"));

    let _ = stop_tx.send(());
    let _ = server_task.await;
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn test_agent_history_route_serves_the_conversation_from_a_transcript() {
    use std::io::Write;

    let home = std::env::temp_dir().join(format!(
        "ferryx-agent-history-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let sessions = home
        .join(".omo")
        .join("agent")
        .join("sessions")
        .join("--proj--");
    std::fs::create_dir_all(&sessions).expect("create sessions dir");
    let session_id = "01a0d650-db7a-7817-a21b-7be552a81e89";
    let transcript = sessions.join(format!("2026-09-25T00-00-00-000Z_{session_id}.jsonl"));
    let mut file = std::fs::File::create(&transcript).expect("create transcript");
    writeln!(
        file,
        r#"{{"type":"session","id":"{session_id}","cwd":"/proj"}}"#
    )
    .unwrap();
    writeln!(
        file,
        r#"{{"type":"message","id":"u1","message":{{"role":"user","content":[{{"type":"text","text":"what changed in the parser?"}}]}}}}"#
    )
    .unwrap();
    writeln!(
        file,
        r#"{{"type":"custom_message","customType":"x","content":"HIDDEN_DIRECTIVE","display":false}}"#
    )
    .unwrap();
    writeln!(
        file,
        r#"{{"type":"message","id":"a1","message":{{"role":"assistant","content":[{{"type":"text","text":"It now streams line by line."}}]}}}}"#
    )
    .unwrap();
    writeln!(file, "not json at all").unwrap();
    drop(file);

    let terminal_service = Arc::new(TerminalService::default());
    let registry = WorkspaceRegistry::new();
    let state = Arc::new(RemoteGatewayState::new(terminal_service, registry));
    *state.agent_history_home.write() = Some(home.clone());
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, _device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "agent-history-device")
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = create_remote_router(Arc::clone(&state));
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await
            .unwrap();
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let ok = client
        .get(format!("http://{addr}/api/v1/agent-history/{session_id}"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("agent-history request");
    assert_eq!(ok.status(), StatusCode::OK);
    let body: serde_json::Value = ok.json().await.expect("json body");
    let items = body["items"].as_array().expect("items array");
    assert_eq!(
        items.len(),
        2,
        "only the two message records are the conversation"
    );
    assert_eq!(items[0]["role"], "user");
    assert_eq!(items[0]["text"], "what changed in the parser?");
    assert_eq!(items[1]["role"], "assistant");
    assert_eq!(items[1]["text"], "It now streams line by line.");
    let serialized = body.to_string();
    assert!(
        !serialized.contains("HIDDEN_DIRECTIVE"),
        "display:false records must never reach the client"
    );

    let traversal = client
        .get(format!("http://{addr}/api/v1/agent-history/..%2F..%2Fetc"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("traversal request");
    assert_eq!(traversal.status(), StatusCode::BAD_REQUEST);

    let missing = client
        .get(format!(
            "http://{addr}/api/v1/agent-history/00000000-0000-0000-0000-000000000000"
        ))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("missing request");
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    let _ = stop_tx.send(());
    let _ = server_task.await;
    let _ = std::fs::remove_dir_all(&home);
}

struct CwdStubBackend {
    session_id: String,
    cwd: std::path::PathBuf,
}

impl crate::remote::backend::RemoteSessionBackend for CwdStubBackend {
    fn list_sessions(&self) -> futures_util::future::BoxFuture<'_, Vec<String>> {
        Box::pin(async move { vec![self.session_id.clone()] })
    }
    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<RemoteSessionDetails, String>> {
        let matches = session_id == self.session_id;
        let cwd = self.cwd.clone();
        let id = self.session_id.clone();
        Box::pin(async move {
            if !matches {
                return Err("unknown session".to_string());
            }
            Ok(RemoteSessionDetails {
                session_id: id,
                workspace_id: Some("ferryx".to_string()),
                worktree_label: Some("main".to_string()),
                worktree_path: Some(cwd),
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
        Box::pin(async { Err("attach unsupported".into()) })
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
        _signal: TerminalSignal,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn test_agent_history_resolves_the_transcript_by_session_cwd() {
    use std::io::Write;

    let home = std::env::temp_dir().join(format!(
        "ferryx-agent-cwd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let cwd = "/Volumes/T9-Mac/project/ferryx";
    let slug = "--Volumes-T9-Mac-project-ferryx--";
    let dir = home.join(".omo").join("agent").join("sessions").join(slug);
    std::fs::create_dir_all(&dir).expect("create sessions dir");

    let agent_session_id = "01a0d650-db7a-7817-a21b-7be552a81e89";
    let path = dir.join(format!("2026-09-25T00-00-00-000Z_{agent_session_id}.jsonl"));
    let mut file = std::fs::File::create(&path).expect("create transcript");
    writeln!(file, r#"{{"type":"message","id":"u1","message":{{"role":"user","content":[{{"type":"text","text":"first real prompt"}}]}}}}"#).unwrap();
    writeln!(file, r#"{{"type":"message","id":"a1","message":{{"role":"assistant","content":[{{"type":"text","text":"first real answer"}}]}}}}"#).unwrap();
    drop(file);

    let ferryx_session_id = "458d2968-1dfc-4ded-bf05-ed0daa652e5d";
    let backend = Arc::new(CwdStubBackend {
        session_id: ferryx_session_id.to_string(),
        cwd: std::path::PathBuf::from(cwd),
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        backend,
        WorkspaceRegistry::new(),
    ));
    *state.agent_history_home.write() = Some(home.clone());
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, _device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "agent-cwd-device")
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = create_remote_router(Arc::clone(&state));
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await
            .unwrap();
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let probed = state
        .session_backend
        .describe_session(ferryx_session_id)
        .await
        .expect("stub describe_session must succeed");
    assert_eq!(
        probed.worktree_path.as_deref(),
        Some(std::path::Path::new(cwd)),
        "stub backend must report the session cwd"
    );
    let direct = crate::agent_transcript::latest_transcript_for_cwd(
        &std::path::PathBuf::from(&home),
        cwd,
        Some(ferryx_session_id),
    );
    assert!(
        direct.is_some(),
        "cwd-scoped lookup must find the fixture under {:?}",
        home
    );

    let response = client
        .get(format!(
            "http://{addr}/api/v1/agent-history/{ferryx_session_id}"
        ))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("agent-history request");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the ferryx session id must resolve through the session cwd"
    );
    let body: serde_json::Value = response.json().await.expect("json body");
    let items = body["items"].as_array().expect("items array");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["role"], "user");
    assert_eq!(items[0]["text"], "first real prompt");
    assert_eq!(items[1]["role"], "assistant");
    assert_eq!(items[1]["text"], "first real answer");

    let _ = stop_tx.send(());
    let _ = server_task.await;
    let _ = std::fs::remove_dir_all(&home);
}

struct SharedCwdStubBackend {
    session_ids: Vec<String>,
    cwd: std::path::PathBuf,
}

impl crate::remote::backend::RemoteSessionBackend for SharedCwdStubBackend {
    fn list_sessions(&self) -> futures_util::future::BoxFuture<'_, Vec<String>> {
        let ids = self.session_ids.clone();
        Box::pin(async move { ids })
    }
    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<RemoteSessionDetails, String>> {
        let matches = self.session_ids.iter().any(|id| id == session_id);
        let cwd = self.cwd.clone();
        let id = session_id.to_string();
        Box::pin(async move {
            if !matches {
                return Err("unknown session".to_string());
            }
            Ok(RemoteSessionDetails {
                session_id: id,
                workspace_id: Some("ferryx".to_string()),
                worktree_label: Some("main".to_string()),
                worktree_path: Some(cwd),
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
        Box::pin(async { Err("attach unsupported".into()) })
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
        _signal: TerminalSignal,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn test_agent_history_never_guesses_when_two_sessions_share_a_cwd() {
    use std::io::Write;

    let home = std::env::temp_dir().join(format!(
        "ferryx-agent-shared-cwd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let cwd = "/Volumes/T9-Mac/project/ferryx";
    let slug = "--Volumes-T9-Mac-project-ferryx--";
    let dir = home.join(".omo").join("agent").join("sessions").join(slug);
    std::fs::create_dir_all(&dir).expect("create sessions dir");

    let agent_session_id = "01a0d650-db7a-7817-a21b-7be552a81e89";
    let path = dir.join(format!("2026-09-25T00-00-00-000Z_{agent_session_id}.jsonl"));
    let mut file = std::fs::File::create(&path).expect("create transcript");
    writeln!(file, r#"{{"type":"message","id":"u1","message":{{"role":"user","content":[{{"type":"text","text":"ambiguous prompt"}}]}}}}"#).unwrap();
    writeln!(file, r#"{{"type":"message","id":"a1","message":{{"role":"assistant","content":[{{"type":"text","text":"ambiguous answer"}}]}}}}"#).unwrap();
    drop(file);

    let ferryx_session_1 = "11111111-1111-1111-1111-111111111111";
    let ferryx_session_2 = "22222222-2222-2222-2222-222222222222";
    let shared_backend = Arc::new(SharedCwdStubBackend {
        session_ids: vec![ferryx_session_1.to_string(), ferryx_session_2.to_string()],
        cwd: std::path::PathBuf::from(cwd),
    });
    let state1 = Arc::new(RemoteGatewayState::new_with_backend(
        shared_backend,
        WorkspaceRegistry::new(),
    ));
    *state1.agent_history_home.write() = Some(home.clone());
    let pin1 = state1
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token1, _device1) = state1
        .auth_manager
        .exchange_pairing_code(&pin1, "agent-shared-cwd-device-1")
        .unwrap();

    let listener1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr1 = listener1.local_addr().unwrap();
    let router1 = create_remote_router(Arc::clone(&state1));
    let (stop_tx1, stop_rx1) = tokio::sync::oneshot::channel::<()>();
    let server_task1 = tokio::spawn(async move {
        axum::serve(listener1, router1)
            .with_graceful_shutdown(async {
                let _ = stop_rx1.await;
            })
            .await
            .unwrap();
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. When two sessions share the cwd, resolving a non-matching session id must NOT return 200 OK
    // and must not return the transcript text.
    let response1 = client
        .get(format!(
            "http://{addr1}/api/v1/agent-history/{ferryx_session_1}"
        ))
        .header("Authorization", format!("Bearer {token1}"))
        .send()
        .await
        .expect("agent-history request");
    assert_ne!(
        response1.status(),
        StatusCode::OK,
        "two sessions sharing a cwd must never guess latest transcript"
    );
    let body_text1 = response1.text().await.unwrap_or_default();
    assert!(
        !body_text1.contains("ambiguous prompt"),
        "must not leak transcript text when cwd is shared"
    );

    let _ = stop_tx1.send(());
    let _ = server_task1.await;

    // 2. A single session in the cwd must still resolve through the cwd fallback.
    let single_backend = Arc::new(CwdStubBackend {
        session_id: ferryx_session_1.to_string(),
        cwd: std::path::PathBuf::from(cwd),
    });
    let state2 = Arc::new(RemoteGatewayState::new_with_backend(
        single_backend,
        WorkspaceRegistry::new(),
    ));
    *state2.agent_history_home.write() = Some(home.clone());
    let pin2 = state2
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token2, _device2) = state2
        .auth_manager
        .exchange_pairing_code(&pin2, "agent-shared-cwd-device-2")
        .unwrap();

    let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let router2 = create_remote_router(Arc::clone(&state2));
    let (stop_tx2, stop_rx2) = tokio::sync::oneshot::channel::<()>();
    let server_task2 = tokio::spawn(async move {
        axum::serve(listener2, router2)
            .with_graceful_shutdown(async {
                let _ = stop_rx2.await;
            })
            .await
            .unwrap();
    });

    let response2 = client
        .get(format!(
            "http://{addr2}/api/v1/agent-history/{ferryx_session_1}"
        ))
        .header("Authorization", format!("Bearer {token2}"))
        .send()
        .await
        .expect("agent-history single session request");
    assert_eq!(
        response2.status(),
        StatusCode::OK,
        "single session in cwd must resolve"
    );
    let body2: serde_json::Value = response2.json().await.expect("json body");
    let items2 = body2["items"].as_array().expect("items array");
    assert_eq!(items2.len(), 2);
    assert_eq!(items2[0]["text"], "ambiguous prompt");

    let _ = stop_tx2.send(());
    let _ = server_task2.await;
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn test_agent_history_reports_continuation_pagination() {
    use std::io::Write;

    let home = std::env::temp_dir().join(format!(
        "ferryx-agent-pager-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let sessions = home
        .join(".omo")
        .join("agent")
        .join("sessions")
        .join("--proj--");
    std::fs::create_dir_all(&sessions).expect("create sessions dir");
    let session_id = "01a0d650-db7a-7817-a21b-7be552a81e89";
    let transcript = sessions.join(format!("2026-09-25T00-00-00-000Z_{session_id}.jsonl"));
    let mut file = std::fs::File::create(&transcript).expect("create transcript");
    for i in 0..5 {
        writeln!(
            file,
            r#"{{"type":"message","id":"m{i}","message":{{"role":"user","content":[{{"type":"text","text":"message {i}"}}]}}}}"#
        )
        .unwrap();
    }
    drop(file);

    let terminal_service = Arc::new(TerminalService::default());
    let registry = WorkspaceRegistry::new();
    let state = Arc::new(RemoteGatewayState::new(terminal_service, registry));
    *state.agent_history_home.write() = Some(home.clone());
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, _device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "agent-pager-device")
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = create_remote_router(Arc::clone(&state));
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await
            .unwrap();
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let first_body: serde_json::Value = client
        .get(format!("http://{addr}/api/v1/agent-history/{session_id}"))
        .header("Authorization", format!("Bearer {token}"))
        .query(&[("limit", "2")])
        .send()
        .await
        .expect("first agent-history request")
        .json()
        .await
        .expect("first json body");
    let first_items = first_body["items"].as_array().expect("items array");
    assert_eq!(
        first_items.len(),
        2,
        "limit=2 must return the newest two messages"
    );
    assert_eq!(
        first_items[0]["ordinal"].as_u64(),
        Some(3_u64),
        "ordinal 3 expected"
    );
    assert_eq!(
        first_items[1]["ordinal"].as_u64(),
        Some(4_u64),
        "ordinal 4 expected"
    );
    assert!(
        first_body["partial"].as_bool() == Some(true),
        "older history remains"
    );
    assert!(
        first_body["nextCursor"].as_u64() == Some(3_u64),
        "nextCursor is the oldest returned ordinal"
    );

    let second_body: serde_json::Value = client
        .get(format!("http://{addr}/api/v1/agent-history/{session_id}"))
        .header("Authorization", format!("Bearer {token}"))
        .query(&[("limit", "2"), ("cursor", "3")])
        .send()
        .await
        .expect("second agent-history request")
        .json()
        .await
        .expect("second json body");
    let second_items = second_body["items"].as_array().expect("items array");
    assert_eq!(
        second_items.len(),
        2,
        "cursor=3 must return the two older messages"
    );
    assert_eq!(
        second_items[0]["ordinal"].as_u64(),
        Some(1_u64),
        "ordinal 1 expected"
    );
    assert_eq!(
        second_items[1]["ordinal"].as_u64(),
        Some(2_u64),
        "ordinal 2 expected"
    );
    assert!(
        second_body["partial"].as_bool() == Some(true),
        "older history remains"
    );
    assert!(
        second_body["nextCursor"].as_u64() == Some(1_u64),
        "nextCursor is the oldest returned ordinal"
    );

    let final_body: serde_json::Value = client
        .get(format!("http://{addr}/api/v1/agent-history/{session_id}"))
        .header("Authorization", format!("Bearer {token}"))
        .query(&[("limit", "2"), ("cursor", "1")])
        .send()
        .await
        .expect("final agent-history request")
        .json()
        .await
        .expect("final json body");
    let final_items = final_body["items"].as_array().expect("items array");
    assert_eq!(
        final_items.len(),
        1,
        "cursor=1 must return only the oldest message"
    );
    assert_eq!(
        final_items[0]["ordinal"].as_u64(),
        Some(0_u64),
        "ordinal 0 expected"
    );
    assert!(
        final_body["partial"].as_bool() == Some(false),
        "oldest message included"
    );
    assert!(
        final_body["nextCursor"].is_null(),
        "no older history means no cursor"
    );

    let _ = stop_tx.send(());
    let _ = server_task.await;
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn test_agent_history_walks_a_long_transcript_back_to_its_first_message() {
    use std::io::Write;

    let home = std::env::temp_dir().join(format!(
        "ferryx-agent-long-pager-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let sessions = home
        .join(".omo")
        .join("agent")
        .join("sessions")
        .join("--proj--");
    std::fs::create_dir_all(&sessions).expect("create sessions dir");
    let session_id = "01a0d650-db7a-7817-a21b-7be552a81e90";
    let transcript = sessions.join(format!("2026-09-25T00-00-00-000Z_{session_id}.jsonl"));
    let mut file = std::fs::File::create(&transcript).expect("create transcript");
    for i in 0..3200 {
        writeln!(
            file,
            r#"{{"type":"message","id":"m{i}","message":{{"role":"user","content":[{{"type":"text","text":"message {i}"}}]}}}}"#
        )
        .unwrap();
    }
    drop(file);

    let terminal_service = Arc::new(TerminalService::default());
    let registry = WorkspaceRegistry::new();
    let state = Arc::new(RemoteGatewayState::new(terminal_service, registry));
    *state.agent_history_home.write() = Some(home.clone());
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, _device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "agent-long-pager-device")
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = create_remote_router(Arc::clone(&state));
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await
            .unwrap();
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let mut collected_ordinals: Vec<u64> = Vec::new();
    let mut text_by_ordinal: std::collections::HashMap<u64, String> =
        std::collections::HashMap::new();
    let mut next_cursor: Option<u64> = None;
    let mut page_count: usize = 0;

    loop {
        page_count += 1;
        assert!(
            page_count <= 20,
            "walk exceeded 20 pages (infinite loop or paging bug); page_count={page_count}"
        );

        let mut query_params: Vec<(&str, String)> = vec![("limit", "200".to_string())];
        if let Some(cursor_val) = next_cursor {
            query_params.push(("cursor", cursor_val.to_string()));
        }

        let body: serde_json::Value = client
            .get(format!("http://{addr}/api/v1/agent-history/{session_id}"))
            .header("Authorization", format!("Bearer {token}"))
            .query(&query_params)
            .send()
            .await
            .expect("paged agent-history request")
            .json()
            .await
            .expect("paged json body");

        let items = body["items"].as_array().expect("items array");
        assert!(
            !items.is_empty() && items.len() <= 200,
            "page {page_count} items len {} must be between 1 and 200",
            items.len()
        );

        let page_ordinals: Vec<u64> = items
            .iter()
            .map(|item| item["ordinal"].as_u64().expect("item ordinal as u64"))
            .collect();

        // Ordinals strictly ascending within the page
        for window in page_ordinals.windows(2) {
            assert!(
                window[0] < window[1],
                "page {page_count} ordinals must be strictly ascending: {} < {}",
                window[0],
                window[1]
            );
        }

        // The page's largest ordinal is smaller than every ordinal already collected
        let page_max = *page_ordinals.iter().max().unwrap();
        for &seen in &collected_ordinals {
            assert!(
                page_max < seen,
                "page {page_count} max ordinal {page_max} must be strictly smaller than seen ordinal {seen}"
            );
        }

        for item in items {
            let ord = item["ordinal"].as_u64().unwrap();
            if let Some(txt) = item["text"].as_str() {
                text_by_ordinal.insert(ord, txt.to_string());
            }
        }

        collected_ordinals.extend(page_ordinals);

        if let Some(cursor_num) = body["nextCursor"].as_u64() {
            next_cursor = Some(cursor_num);
        } else {
            assert!(
                body["nextCursor"].is_null(),
                "nextCursor must be a number or null"
            );
            break;
        }
    }

    assert_eq!(
        page_count, 16,
        "exactly 16 pages expected for 3200 messages / 200 per page"
    );

    let mut sorted_ordinals = collected_ordinals.clone();
    sorted_ordinals.sort_unstable();
    let expected_ordinals: Vec<u64> = (0..3200).collect();
    assert_eq!(
        sorted_ordinals, expected_ordinals,
        "sorted collected ordinals must cover all 0..3200"
    );
    assert_eq!(
        text_by_ordinal.get(&0).map(String::as_str),
        Some("message 0"),
        "text of ordinal 0 must be 'message 0'"
    );

    // Fetch once with limit=200&before=1600 and once with limit=200&cursor=1600
    let before_body: serde_json::Value = client
        .get(format!("http://{addr}/api/v1/agent-history/{session_id}"))
        .header("Authorization", format!("Bearer {token}"))
        .query(&[("limit", "200"), ("before", "1600")])
        .send()
        .await
        .expect("agent-history limit=200&before=1600 request")
        .json()
        .await
        .expect("before json body");
    let before_items = before_body["items"].as_array().expect("before items array");

    let cursor_body: serde_json::Value = client
        .get(format!("http://{addr}/api/v1/agent-history/{session_id}"))
        .header("Authorization", format!("Bearer {token}"))
        .query(&[("limit", "200"), ("cursor", "1600")])
        .send()
        .await
        .expect("agent-history limit=200&cursor=1600 request")
        .json()
        .await
        .expect("cursor json body");
    let cursor_items = cursor_body["items"].as_array().expect("cursor items array");

    assert!(
        !before_items.is_empty(),
        "before items array must be non-empty"
    );
    assert_eq!(
        before_items, cursor_items,
        "items from ?before=1600 and ?cursor=1600 must be equal"
    );

    let _ = stop_tx.send(());
    let _ = server_task.await;
    let _ = std::fs::remove_dir_all(&home);
}
#[tokio::test]
async fn test_remote_server_handle_prepare_and_replace_relay_contract() {
    use futures_util::{SinkExt, StreamExt};

    // RAII cleanup guard to guarantee all spawned background tasks are aborted even on panic.
    struct TestCleanupGuard {
        tasks: Vec<tokio::task::JoinHandle<()>>,
    }
    impl Drop for TestCleanupGuard {
        fn drop(&mut self) {
            for task in &self.tasks {
                task.abort();
            }
        }
    }
    let mut cleanup_guard = TestCleanupGuard { tasks: Vec::new() };

    let root = tempfile::tempdir().unwrap();
    let server = crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("data/config")),
        Some(root.path().join("data/auth")),
    );
    let state = server.remote_state().clone();

    // 1. Owned loopback mock relay handling both bearer-token and identity-challenge handshakes.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = listener.local_addr().unwrap();
    let relay_url = format!("http://{relay_addr}");
    let gateway_addr: SocketAddr = "127.0.0.1:8899".parse().unwrap();

    let (active_supervision_tx, active_supervision_rx) = tokio::sync::oneshot::channel();
    let mock_server_task = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let has_auth_header =
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let has_auth_header_cb = std::sync::Arc::clone(&has_auth_header);
            let callback = crate::remote::InspectHandshake(
                move |req: &tokio_tungstenite::tungstenite::handshake::server::Request| {
                    if req.headers().contains_key("authorization") {
                        has_auth_header_cb.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                },
            );
            if let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await {
                let is_token = has_auth_header.load(std::sync::atomic::Ordering::SeqCst);
                let mut authed = is_token;
                if !is_token {
                    let challenge = serde_json::json!({
                        "nonce": "test-nonce-12345",
                        "timestamp": 1_700_000_000u64,
                    });
                    if ws
                        .send(tokio_tungstenite::tungstenite::Message::Text(
                            challenge.to_string().into(),
                        ))
                        .await
                        .is_ok()
                    {
                        if let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(_auth))) =
                            ws.next().await
                        {
                            let resp = serde_json::json!({
                                "success": true,
                            });
                            if ws
                                .send(tokio_tungstenite::tungstenite::Message::Text(
                                    resp.to_string().into(),
                                ))
                                .await
                                .is_ok()
                            {
                                authed = true;
                            }
                        }
                    }
                }
                if authed {
                    // Await client post-auth message (RegisterPairingPin) to prove client consumed
                    // auth success and entered steady-state control supervision.
                    while let Some(Ok(msg)) = ws.next().await {
                        if let tokio_tungstenite::tungstenite::Message::Text(txt) = msg {
                            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
                                let pin =
                                    val.get("pin").and_then(|v| v.as_str()).unwrap_or("123456");
                                let machine_id = val
                                    .get("machineId")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("m-test");
                                let ack = serde_json::json!({
                                    "generation": 1,
                                    "pin": pin,
                                    "machineId": machine_id,
                                    "status": "registered",
                                });
                                let _ = ws
                                    .send(tokio_tungstenite::tungstenite::Message::Text(
                                        ack.to_string().into(),
                                    ))
                                    .await;
                                let _ = active_supervision_tx.send(());
                                // Service socket until closed
                                while let Some(Ok(_)) = ws.next().await {}
                                break;
                            }
                        }
                    }
                }
            }
        }
    });
    cleanup_guard.tasks.push(mock_server_task);

    // 2. prepare_relay validates relay URL, loads identity, and builds client.
    let client_1 =
        RemoteServerHandle::prepare_relay(Arc::clone(&state), Some(&relay_url), gateway_addr)
            .await
            .expect("prepare_relay must succeed with owned loopback URL");

    assert_eq!(
        client_1.pairing_coordinator().state(),
        crate::remote::PairingState::Created
    );

    // 3. First registration via replace_relay publishes coordinator and spawns task.
    let (shutdown_tx, _) = tokio::sync::oneshot::channel();
    let mut handle = RemoteServerHandle {
        shutdown_tx,
        relay_task: None,
        _extra_shutdown_txs: Vec::new(),
        listeners: Vec::new(),
        published_pairing: None,
        gate_status: DirectGatewayGateStatus::LoopbackOnly,
    };

    let prev = handle.replace_relay(Arc::clone(&state), client_1.clone());
    assert!(prev.is_none(), "first replace has no previous task");

    let (c1, epoch_1) = {
        let pairing = state.relay_pairing.read();
        let p = pairing.as_ref().expect("pairing coordinator published");
        (p.coordinator.clone(), p.epoch)
    };
    assert!(
        state.relay_client.read().is_some(),
        "relay_client published"
    );
    assert!(handle.relay_task.is_some(), "relay_task active");

    // 4. Trigger pairing generation; prove client consumed auth success, received internal
    // registration request, and transmitted post-auth message over the control channel.
    let reg_client = client_1.clone();
    let reg_task = tokio::spawn(async move {
        reg_client
            .pairing_coordinator()
            .generate_scoped_pairing(
                std::time::Duration::from_secs(60),
                crate::remote::auth::DevicePermission::Control,
                crate::remote::auth::DeviceAccessScope::Machine,
            )
            .await
    });
    cleanup_guard.tasks.push(tokio::spawn(async move {
        let _ = reg_task.await;
    }));

    let supervision_res =
        tokio::time::timeout(std::time::Duration::from_secs(5), active_supervision_rx).await;
    assert!(
        supervision_res.is_ok(),
        "active supervision post-auth event timed out"
    );

    // 5. Second registration replaces supervisor, aborts active task, advances epoch.
    let client_2 =
        RemoteServerHandle::prepare_relay(Arc::clone(&state), Some(&relay_url), gateway_addr)
            .await
            .expect("second prepare_relay succeeds");

    let prev_task = handle.replace_relay(Arc::clone(&state), client_2);
    assert!(prev_task.is_some(), "second replace returns previous task");
    let join_res =
        tokio::time::timeout(std::time::Duration::from_secs(5), prev_task.unwrap()).await;
    assert!(join_res.is_ok(), "previous task join timed out");
    let join_err = join_res
        .unwrap()
        .expect_err("previous task must be aborted");
    assert!(join_err.is_cancelled(), "previous task was cancelled");

    let epoch_2 = {
        let pairing = state.relay_pairing.read();
        let p = pairing.as_ref().expect("pairing coordinator updated");
        p.epoch
    };
    assert!(
        epoch_2 > epoch_1,
        "epoch must monotonically advance on replacement"
    );

    // 6. Teardown clears both pairing coordinator and relay_client under epoch ownership.
    let last_task = handle.stop();
    if let Some(t) = last_task {
        let join_res = tokio::time::timeout(std::time::Duration::from_secs(5), t).await;
        assert!(join_res.is_ok(), "last task join timed out");
        let join_err = join_res.unwrap().expect_err("last task must be aborted");
        assert!(join_err.is_cancelled(), "last task was cancelled");
    }

    assert!(
        state.relay_pairing.read().is_none(),
        "relay_pairing cleared on stop"
    );
    assert!(
        state.relay_client.read().is_none(),
        "relay_client cleared on stop"
    );

    // 7. Stale epoch isolation: a retired predecessor handle cannot clear newer state.
    let (stale_shutdown_tx, _) = tokio::sync::oneshot::channel();
    let stale_handle = RemoteServerHandle {
        shutdown_tx: stale_shutdown_tx,
        relay_task: None,
        _extra_shutdown_txs: Vec::new(),
        listeners: Vec::new(),
        published_pairing: Some((Arc::clone(&state), epoch_1)), // stale epoch!
        gate_status: DirectGatewayGateStatus::LoopbackOnly,
    };

    let next_epoch = epoch_2 + 1;
    *state.relay_pairing.write() = Some(crate::remote::state::PublishedPairing {
        coordinator: c1.clone(),
        epoch: next_epoch,
    });
    *state.relay_client.write() = Some(crate::remote::relay_client::RelayClient::with_gateway(
        &relay_url,
        "dummy",
        gateway_addr.to_string(),
    ));

    let _ = stale_handle.stop();

    assert!(
        state.relay_pairing.read().is_some(),
        "stale handle must not clear newer pairing"
    );
    assert!(
        state.relay_client.read().is_some(),
        "stale handle must not clear newer client"
    );

    *state.relay_pairing.write() = None;
    *state.relay_client.write() = None;

    // Bounded join of mock server task on success path
    for task in cleanup_guard.tasks.drain(..) {
        task.abort();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
    }
}

/// rs-history-r12-2: an SSH-remote pane's prompt detectors must never be fed a gateway-local
/// transcript, even when the remote project path matches a local cwd folder holding exactly one
/// store and nothing else identifies the session.
#[tokio::test]
async fn reference_chat_session_jsonl_never_binds_a_local_store_for_an_ssh_remote_session() {
    let root = tempfile::tempdir().unwrap();
    let server = crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("data/config")),
        Some(root.path().join("data/auth")),
    );
    let state = server.remote_state().clone();
    let home = root.path().join("home");
    *state.agent_history_home.write() = Some(home.clone());

    let backend_session_id = "b6a4d1c9-2e77-4f3a-9c58-0d5a7e91b2aa";
    let cwd = "/Users/me/app";
    let folder = home
        .join(".omo")
        .join("agent")
        .join("sessions")
        .join(crate::remote::reference_chat::history_omo::omo_session_folder(cwd));
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("2026-01-01T00-00-00-000Z_01a0d650-db7a-7817-a21b-7be552a81e89.jsonl"),
        "{\"type\":\"session\",\"id\":\"01a0d650-db7a-7817-a21b-7be552a81e89\",\"cwd\":\"/Users/me/app\"}\n",
    )
    .unwrap();

    let identity = reference_history::ReferenceHistoryIdentity::new(
        reference_types::ReferenceTargetRef::without_provider_session(
            crate::scoped_contracts::TargetRef {
                host_id: "host-a".into(),
                owner_id: "owner-a".into(),
                epoch: crate::scoped_contracts::Epoch(1),
                backend_session_id: backend_session_id.into(),
            },
        ),
        "omo",
    )
    .with_cwd(cwd);

    // Control: a local pane with this cwd still binds the lone store via the cwd fallback.
    assert!(
        reference_chat_session_jsonl(&state, &identity)
            .await
            .is_some(),
        "the fixture must reach the cwd fallback for a local session"
    );

    let store_path = state
        .machine_services
        .as_ref()
        .expect("machine services")
        .sessions
        .remote_sessions_store_path()
        .to_path_buf();
    let store = serde_json::json!({
        "version": 3,
        "remoteSessions": [{
            "descriptor": {
                "backendSessionId": backend_session_id,
                "config": {
                    "host": { "authMethod": "agent", "hostname": "203.0.113.7", "id": "ssh-test" },
                    "environment": { "home": "/home/remote", "platform": "posix" },
                    "projectPath": cwd,
                },
            },
        }],
    });
    std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
    std::fs::write(&store_path, store.to_string()).unwrap();
    assert!(reference_chat_session_is_remote(&state, backend_session_id).await);

    assert_eq!(
        reference_chat_session_jsonl(&state, &identity).await,
        None,
        "an SSH-remote session was handed a gateway-local transcript"
    );
}

#[tokio::test]
async fn prepare_relay_failure_preserves_existing_supervisor_and_state() {
    let temp_dir = std::env::temp_dir().join(format!(
        "test_prepare_err_preserves_{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&temp_dir).unwrap();

    // The auth store's parent directory doubles as the identity directory, so the
    // fixture never touches the canonical per-user identity.
    let state = Arc::new(RemoteGatewayState::new_with_paths(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
        Some(temp_dir.join("remote-config.json")),
        Some(temp_dir.join("remote-auth.json")),
    ));
    {
        let mut config = state.config.write();
        config.mode = RemoteNetworkMode::Relay;
    }

    // Setup an existing supervisor task and published pairing with dynamically derived initial epoch
    let initial_epoch = crate::remote::state::RELAY_PAIRING_EPOCH
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let auth_mgr = (*state.auth_manager).clone();
    let (pin_tx, _pin_rx) = tokio::sync::mpsc::channel(1);
    let coordinator = crate::remote::relay_client::PairingCoordinator::new_with_auth(
        "machine-initial",
        pin_tx,
        auth_mgr,
    );
    *state.relay_pairing.write() = Some(crate::remote::state::PublishedPairing {
        coordinator: coordinator.clone(),
        epoch: initial_epoch,
    });

    let (abort_notify_tx, mut abort_notify_rx) = tokio::sync::oneshot::channel::<()>();
    struct DropAbortNotifier(Option<tokio::sync::oneshot::Sender<()>>);
    impl Drop for DropAbortNotifier {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }
    // Built before the spawn so the guard's destructor fires even when the task is
    // aborted before its first poll.
    let abort_notifier = DropAbortNotifier(Some(abort_notify_tx));
    let initial_task = tokio::spawn(async move {
        let _drop_guard = abort_notifier;
        std::future::pending::<()>().await;
    });

    let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
    let handle = RemoteServerHandle {
        shutdown_tx,
        relay_task: Some(initial_task),
        _extra_shutdown_txs: Vec::new(),
        listeners: Vec::new(),
        published_pairing: Some((Arc::clone(&state), initial_epoch)),
        gate_status: DirectGatewayGateStatus::LoopbackOnly,
    };

    let dummy_addr: SocketAddr = "127.0.0.1:8899".parse().unwrap();
    // Malformed URL must fail validation in prepare_relay
    let result = RemoteServerHandle::prepare_relay(
        Arc::clone(&state),
        Some("not-a-valid-url"),
        dummy_addr,
    )
    .await;

    assert!(
        result.is_err(),
        "Invalid relay url should fail prepare_relay"
    );
    // State must remain unmutated on error: existing coordinator and epoch preserved
    let current_epoch = state
        .relay_pairing
        .read()
        .as_ref()
        .expect("pairing must still exist")
        .epoch;
    assert_eq!(current_epoch, initial_epoch);
    // Initial relay task must still be running (abort notifier not fired)
    assert!(
        abort_notify_rx.try_recv().is_err(),
        "initial task must not have been dropped"
    );
    assert!(handle.relay_task.as_ref().is_some_and(|t| !t.is_finished()));

    // Clean up: stopping the handle must abort the supervisor task, whose drop guard then
    // signals - a discarded timeout would leave that cleanup unproven.
    handle.stop();
    tokio::time::timeout(std::time::Duration::from_secs(1), abort_notify_rx)
        .await
        .expect("supervisor task must be aborted within 1s of handle.stop()")
        .expect("drop guard must signal when the supervisor task is aborted");
    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn prepare_and_replace_relay_preserves_listener_continuity() {
    let temp_dir = std::env::temp_dir().join(format!(
        "test_prepare_replace_existing_{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&temp_dir).unwrap();

    // Same identity isolation as the failure test: auth store inside the temp dir.
    let state = Arc::new(RemoteGatewayState::new_with_paths(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
        Some(temp_dir.join("remote-config.json")),
        Some(temp_dir.join("remote-auth.json")),
    ));
    {
        let mut config = state.config.write();
        config.mode = RemoteNetworkMode::Relay;
    }

    // Start a real local fake relay listener on loopback
    let fake_relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fake_relay_addr = fake_relay_listener.local_addr().unwrap();
    let fake_relay_url = format!("ws://{fake_relay_addr}");

    // Spawn mock relay accepting control WS and completing challenge handshake
    let (handshake_completed_tx, handshake_completed_rx) =
        tokio::sync::oneshot::channel::<()>();
    let fake_relay_server = tokio::spawn(async move {
        let (tcp, _) = fake_relay_listener
            .accept()
            .await
            .expect("relay listener accept");
        let mut socket = tokio_tungstenite::accept_async(tcp)
            .await
            .expect("relay ws accept");
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let challenge = crate::remote::protocol::ControlChallenge {
            audience: None,
            nonce: "mock-test-challenge".into(),
            timestamp: now_secs,
            capabilities: Vec::new(),
        };
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&challenge).unwrap().into(),
            ))
            .await
            .expect("send challenge");

        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
            .await
            .expect("timed out waiting for control auth")
            .expect("control auth frame exists")
            .expect("control auth frame ok");
        let auth: crate::remote::protocol::ControlAuth =
            serde_json::from_str(frame.to_text().expect("auth text"))
                .expect("deserialize auth");
        assert!(!auth.machine_id.is_empty(), "machine_id must be populated");
        assert!(crate::remote::auth::verify_control_challenge(
            &auth.public_key,
            &auth.machine_id,
            "relay",
            &challenge.nonce,
            auth.timestamp,
            &auth.signature
        ));

        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::to_string(&crate::remote::protocol::ControlAuthResponse {
                    success: true,
                    error: None,
                })
                .unwrap()
                .into(),
            ))
            .await
            .expect("send auth response");

        handshake_completed_tx
            .send(())
            .expect("send handshake done");
        // Hold the control channel open until the test aborts this task. Classify the
        // terminal event explicitly: the aborted client drops its socket without a close
        // handshake (tungstenite reports that as a protocol reset), while any other error
        // is a fixture failure and must not be swallowed.
        loop {
            match socket.next().await {
                Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) | None => break,
                Some(Ok(_)) => continue,
                Some(Err(
                    tokio_tungstenite::tungstenite::Error::Protocol(
                        tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
                    ),
                )) => break,
                Some(Err(error)) => panic!("fake relay control socket failed: {error}"),
            }
        }
    });

    // Bind real HTTP loopback gateway to prove listener continuity before & after replace
    let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_addr = gateway_listener.local_addr().unwrap();
    let router = create_remote_router(Arc::clone(&state));
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        axum::serve(gateway_listener, router)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
            .expect("gateway listener must serve until graceful shutdown");
    });

    // Verify gateway health check endpoint works initially
    let http_client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap();
    let initial_health = http_client
        .get(format!("http://{gateway_addr}/api/v1/health"))
        .send()
        .await
        .expect("initial health request must succeed");
    assert_eq!(initial_health.status(), StatusCode::OK);

    // 1. Establish an initial existing supervisor and coordinator
    let initial_epoch = crate::remote::state::RELAY_PAIRING_EPOCH
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let auth_mgr = (*state.auth_manager).clone();
    let (initial_pin_tx, _initial_pin_rx) = tokio::sync::mpsc::channel(1);
    let initial_coordinator = crate::remote::relay_client::PairingCoordinator::new_with_auth(
        "machine-old",
        initial_pin_tx,
        auth_mgr,
    );
    *state.relay_pairing.write() = Some(crate::remote::state::PublishedPairing {
        coordinator: initial_coordinator.clone(),
        epoch: initial_epoch,
    });

    // A long-running task simulating the existing supervisor with a Drop cancellation trigger
    let (old_task_aborted_tx, old_task_aborted_rx) = tokio::sync::oneshot::channel::<()>();
    struct OldSupervisorGuard(Option<tokio::sync::oneshot::Sender<()>>);
    impl Drop for OldSupervisorGuard {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }
    // Built before the spawn so the guard's destructor still signals when the task is
    // aborted before its first poll.
    let supervisor_guard = OldSupervisorGuard(Some(old_task_aborted_tx));
    let initial_task = tokio::spawn(async move {
        let _guard = supervisor_guard;
        std::future::pending::<()>().await;
    });

    let mut handle = RemoteServerHandle {
        shutdown_tx,
        relay_task: Some(initial_task),
        _extra_shutdown_txs: Vec::new(),
        listeners: Vec::new(),
        published_pairing: Some((Arc::clone(&state), initial_epoch)),
        gate_status: DirectGatewayGateStatus::LoopbackOnly,
    };

    // 2. Prepare new relay client targeting the local fake relay
    let new_client = RemoteServerHandle::prepare_relay(
        Arc::clone(&state),
        Some(&fake_relay_url),
        gateway_addr,
    )
    .await
    .expect("prepare_relay should succeed for local fake relay");

    // Prior to replace, state pairing remains the initial one
    assert_eq!(
        state.relay_pairing.read().as_ref().unwrap().epoch,
        initial_epoch
    );

    // 3. Replace relay: this must abort old task and replace coordinator & epoch
    handle.replace_relay(Arc::clone(&state), new_client);

    // Prove old supervisor was aborted deterministically without sleeps
    tokio::time::timeout(std::time::Duration::from_secs(2), old_task_aborted_rx)
        .await
        .expect("timeout waiting for old task to be aborted")
        .expect("old task abort signal received");

    // The epoch must strictly increase
    let replaced_epoch = state
        .relay_pairing
        .read()
        .as_ref()
        .expect("new pairing present")
        .epoch;
    assert!(
        replaced_epoch > initial_epoch,
        "epoch must increment from {initial_epoch} to > {initial_epoch}, got {replaced_epoch}"
    );

    // The pairing published into handle must match the new epoch
    assert_eq!(handle.published_pairing.as_ref().unwrap().1, replaced_epoch);

    // Listener continuity: real HTTP health check request still succeeds immediately after replacement
    let post_swap_health = http_client
        .get(format!("http://{gateway_addr}/api/v1/health"))
        .send()
        .await
        .expect("post-swap health request must succeed");
    assert_eq!(post_swap_health.status(), StatusCode::OK);

    // Wait for the new client to connect to fake relay and perform handshake
    tokio::time::timeout(std::time::Duration::from_secs(5), handshake_completed_rx)
        .await
        .expect("timeout waiting for new relay client to connect to local fake relay")
        .expect("handshake completed signal");

    // 4. Stopping handle must clear pairing only when matching epoch, and stop listener
    handle.stop();
    assert!(
        state.relay_pairing.read().is_none(),
        "pairing must be cleared on stop"
    );

    // Server task must actually finish on the handle's shutdown signal: discarding the
    // timeout result would leave listener continuity cleanup unproven.
    tokio::time::timeout(std::time::Duration::from_secs(2), server_task)
        .await
        .expect("gateway server task must finish within 2s of handle.stop()")
        .expect("gateway server task must not panic");

    fake_relay_server.abort();
    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// A browser session cookie authenticates ordinary handlers as its live device: no bearer is
/// needed for a read, a write still needs the CSRF header, and revoking the device ends it.
#[tokio::test]
async fn web_login_cookie_authenticates_handlers_as_its_live_device() {
    use crate::remote::web_login::{session_cookie_name, WEB_EXCHANGE_PATH};
    let dir = tempfile::tempdir().unwrap();
    let service = install_test_web_login_service(dir.path());
    let state = Arc::new(RemoteGatewayState::new_with_paths(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
        Some(dir.path().join("remote-config.json")),
        Some(dir.path().join("remote-auth.json")),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    state.config.write().port = addr.port();
    let router = create_remote_router(Arc::clone(&state));
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (_token, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "Browser")
        .unwrap();
    let minted = service.mint_ticket(&device.id, addr.port()).unwrap();
    let base = format!("http://{addr}");
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let exchanged = client
        .post(format!("{base}{WEB_EXCHANGE_PATH}"))
        .header(reqwest::header::ORIGIN, &base)
        .json(&serde_json::json!({ "ticket": minted.ticket }))
        .send()
        .await
        .unwrap();
    assert_eq!(exchanged.status(), reqwest::StatusCode::OK);
    let session_prefix = format!("{}=", session_cookie_name(addr.port()));
    let set_cookie = exchanged
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with(&session_prefix))
        .expect("port-named session cookie")
        .to_owned();
    assert!(
        set_cookie.contains("HttpOnly"),
        "session cookie must be HttpOnly"
    );
    assert!(
        set_cookie.contains("SameSite=Strict"),
        "session cookie must be SameSite=Strict"
    );
    let cookie = set_cookie.split(';').next().unwrap().to_owned();
    let session: serde_json::Value = exchanged.json().await.unwrap();
    assert!(session["csrfToken"]
        .as_str()
        .is_some_and(|csrf| !csrf.is_empty()));

    let capabilities = |cookie: &str| {
        client
            .get(format!("{base}/api/v1/capabilities"))
            .header(reqwest::header::COOKIE, cookie)
            .send()
    };
    assert_eq!(
        capabilities(&cookie).await.unwrap().status(),
        reqwest::StatusCode::OK,
        "a cookie-authenticated read needs no bearer"
    );

    let without_csrf = client
        .post(format!("{base}/api/v1/socket-ticket"))
        .header(reqwest::header::COOKIE, &cookie)
        .header(reqwest::header::ORIGIN, &base)
        .json(&serde_json::json!({ "target": "/api/v1/events" }))
        .send()
        .await
        .unwrap();
    assert_eq!(without_csrf.status(), reqwest::StatusCode::FORBIDDEN);

    let csrf = session["csrfToken"].as_str().unwrap().to_owned();
    let with_csrf = client
        .post(format!("{base}/api/v1/socket-ticket"))
        .header(reqwest::header::COOKIE, &cookie)
        .header(reqwest::header::ORIGIN, &base)
        .header(crate::remote::web_login::CSRF_HEADER, &csrf)
        .json(&serde_json::json!({ "target": "/api/v1/events" }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        with_csrf.status(),
        reqwest::StatusCode::OK,
        "a browser session with its CSRF value mints a socket ticket without a bearer"
    );
    let minted_socket: serde_json::Value = with_csrf.json().await.unwrap();
    let socket_ticket = minted_socket["ticket"].as_str().expect("socket ticket");
    let redeemed = consume_socket_ticket(&state, socket_ticket, "/api/v1/events")
        .map(RequestCredential::from_ticket_value)
        .and_then(|credential| credential.device(&state.auth_manager))
        .expect("the ticket redeems as the session's live device");
    assert_eq!(redeemed.id, device.id);

    // The loopback browser session is desktop use: neither its writes nor its sockets keep
    // the host awake.
    state.set_active_selection(RemoteActiveDesktopSelection {
        workspace_id: Some("ws1".into()),
        worktree_slug: Some("main".into()),
        ..Default::default()
    });
    let cookie_write = client
        .post(format!("{base}/api/v1/workspace/select"))
        .header(reqwest::header::COOKIE, &cookie)
        .header(reqwest::header::ORIGIN, &base)
        .header(crate::remote::web_login::CSRF_HEADER, &csrf)
        .json(&serde_json::json!({ "workspaceId": "ws1", "worktreeSlug": "main" }))
        .send()
        .await
        .unwrap();
    assert!(!matches!(
        cookie_write.status(),
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ));
    let events_ticket: serde_json::Value = client
        .post(format!("{base}/api/v1/socket-ticket"))
        .header(reqwest::header::COOKIE, &cookie)
        .header(reqwest::header::ORIGIN, &base)
        .header(crate::remote::web_login::CSRF_HEADER, &csrf)
        .json(&serde_json::json!({ "target": "/api/v1/events" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let events_ticket = events_ticket["ticket"].as_str().expect("events ticket");
    let (mut events, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/api/v1/events?ticket={events_ticket}"
    ))
    .await
    .expect("cookie session events upgrade");
    futures_util::StreamExt::next(&mut events)
        .await
        .expect("snapshot")
        .expect("snapshot frame");
    assert_eq!(state.activity_lease.sockets(), 0);
    assert!(
        !state.activity_lease.wanted(),
        "the loopback browser session must not keep the host awake"
    );
    drop(events);

    let cookie_mint = client
        .post(format!(
            "{base}{}",
            crate::remote::web_login::WEB_LOGIN_TICKET_PATH
        ))
        .header(reqwest::header::COOKIE, &cookie)
        .header(reqwest::header::ORIGIN, &base)
        .header(crate::remote::web_login::CSRF_HEADER, &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(
        cookie_mint.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "a browser session cannot mint itself a browser login ticket"
    );

    state.auth_manager.revoke_device(&device.id).unwrap();
    assert_eq!(
        capabilities(&cookie).await.unwrap().status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "a revoked device's cookie is refused"
    );

    server.abort();
}

fn merge_confirmation() -> crate::ipc::github_pr_write::WriteConfirmation {
    let mut confirmation = crate::ipc::github_pr_write::WriteConfirmation {
        repo_id: "ws1/ws1/feat".into(),
        head_branch: "ferryx/ws1/feat".into(),
        base_branch: "main".into(),
        expected_head_sha: "0123456789abcdef0123456789abcdef01234567".into(),
        action: crate::ipc::github_pr_write::WriteAction::PrMergeSquash,
        request_id: "req-1".into(),
        pr_number: Some(12),
        confirmation_digest: String::new(),
    };
    confirmation.confirmation_digest = confirmation.canonical_digest();
    confirmation
}

/// Checks one phone merge against the gateway's approval ledger, as `github_pr_merge_route`
/// does, and answers the HTTP status a refusal would carry.
fn phone_merge_status(
    state: &RemoteGatewayState,
    device: &DeviceInfo,
    op: super::super::approval_receipts::ApprovalOp,
    receipt_id: &str,
) -> StatusCode {
    let approvals = phone_approvals(state, device.clone(), op)
        .ok()
        .expect("approval ledger");
    match crate::ipc::github_pr_write::authorize_write(
        &crate::ipc::github_pr_write::CallerOrigin::PhoneE2e {
            approval_receipt_id: receipt_id.into(),
        },
        Some(approvals.as_ref()),
        &merge_confirmation(),
        crate::ipc::github_pr_write::WriteAction::PrMergeSquash,
        "ws1/ws1/feat",
    ) {
        Ok(()) => StatusCode::OK,
        Err(error) => {
            assert_eq!(
                error.code,
                crate::ipc::IpcErrorCode::Custom(
                    crate::ipc::github_pr_write::APPROVAL_RECEIPT_INVALID.into()
                )
            );
            ipc_refusal(error).status()
        }
    }
}

/// IS-19: a phone protected write needs a receipt from `POST /api/v1/approvals/issue` bound to
/// its device, op and confirmation digest; a missing, forged, replayed or mismatched receipt is
/// a 403 `APPROVAL_RECEIPT_INVALID`.
#[tokio::test]
async fn approval_receipts_are_issued_bound_and_single_use() {
    use super::super::approval_receipts::ApprovalOp;
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(RemoteGatewayState::new_with_paths(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
        Some(dir.path().join("remote-config.json")),
        Some(dir.path().join("remote-auth.json")),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = create_remote_router(Arc::clone(&state));
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (token, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "Phone")
        .unwrap();
    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (_, other_device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "Other")
        .unwrap();
    let digest = merge_confirmation().confirmation_digest;

    // No receipt and a forged one are refused before anything is issued.
    for receipt in ["", "forged-receipt"] {
        assert_eq!(
            phone_merge_status(&state, &device, ApprovalOp::PrMerge, receipt),
            StatusCode::FORBIDDEN
        );
    }

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let issue = |bearer: Option<&str>, op: &str, target: &str| {
        let request = client
            .post(format!("http://{addr}/api/v1/approvals/issue"))
            .json(&serde_json::json!({ "op": op, "targetDigest": target, "worktreePath": "ws1/feat" }));
        let request = match bearer {
            Some(bearer) => request.header("Authorization", format!("Bearer {bearer}")),
            None => request,
        };
        request.send()
    };
    assert_eq!(
        issue(None, "pr_merge", &digest).await.unwrap().status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        issue(Some(token.as_str()), "pr_merge", "not-a-digest")
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::BAD_REQUEST
    );
    assert_eq!(
        issue(Some(token.as_str()), "commit", &digest)
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::BAD_REQUEST
    );
    let receipt = |response: reqwest::Response| async move {
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        assert!(body["expiresAtMs"].as_u64().is_some_and(|at| at > 0));
        assert_eq!(body["op"], "pr_merge");
        body["receiptId"].as_str().expect("receipt id").to_owned()
    };

    // A fresh receipt approves its write once; the replay fails closed.
    let issued = receipt(
        issue(Some(token.as_str()), "pr_merge", &digest)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        phone_merge_status(&state, &device, ApprovalOp::PrMerge, &issued),
        StatusCode::OK
    );
    assert_eq!(
        phone_merge_status(&state, &device, ApprovalOp::PrMerge, &issued),
        StatusCode::FORBIDDEN
    );

    // The confirmation's own action name is accepted as the op.
    let aliased = receipt(
        issue(Some(token.as_str()), "prMergeSquash", &digest)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        phone_merge_status(&state, &device, ApprovalOp::PrMerge, &aliased),
        StatusCode::OK
    );

    // Another device, another op or another digest never redeems the receipt.
    let stolen = receipt(
        issue(Some(token.as_str()), "pr_merge", &digest)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        phone_merge_status(&state, &other_device, ApprovalOp::PrMerge, &stolen),
        StatusCode::FORBIDDEN
    );
    let wrong_op = receipt(
        issue(Some(token.as_str()), "pr_merge", &digest)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        phone_merge_status(&state, &device, ApprovalOp::Land, &wrong_op),
        StatusCode::FORBIDDEN
    );
    let other_digest = "f".repeat(64);
    let wrong_digest = receipt(
        issue(Some(token.as_str()), "pr_merge", &other_digest)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        phone_merge_status(&state, &device, ApprovalOp::PrMerge, &wrong_digest),
        StatusCode::FORBIDDEN
    );

    server.abort();
}

/// IS-21: a browser session (cookie + CSRF) mints a socket ticket that every machine socket
/// route redeems as the session's live device, exactly once, and an approval receipt with the
/// same credentials; a revoked device's ticket fails closed.
#[tokio::test]
async fn web_session_socket_tickets_redeem_on_machine_sockets_as_the_live_device() {
    use crate::remote::web_login::{session_cookie_name, CSRF_HEADER, WEB_EXCHANGE_PATH};
    let dir = tempfile::tempdir().unwrap();
    let service = install_test_web_login_service(dir.path());
    let state = Arc::new(RemoteGatewayState::new_with_paths(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
        Some(dir.path().join("remote-config.json")),
        Some(dir.path().join("remote-auth.json")),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    state.config.write().port = addr.port();
    let router = create_remote_router(Arc::clone(&state));
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let pin = state
        .auth_manager
        .create_pairing_code(DevicePermission::Control);
    let (_token, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "Browser")
        .unwrap();
    let minted = service.mint_ticket(&device.id, addr.port()).unwrap();
    let base = format!("http://{addr}");
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let exchanged = client
        .post(format!("{base}{WEB_EXCHANGE_PATH}"))
        .header(reqwest::header::ORIGIN, &base)
        .json(&serde_json::json!({ "ticket": minted.ticket }))
        .send()
        .await
        .unwrap();
    assert_eq!(exchanged.status(), reqwest::StatusCode::OK);
    let session_prefix = format!("{}=", session_cookie_name(addr.port()));
    let cookie = exchanged
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with(&session_prefix))
        .expect("port-named session cookie")
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let session: serde_json::Value = exchanged.json().await.unwrap();
    let csrf = session["csrfToken"]
        .as_str()
        .expect("csrf token")
        .to_owned();

    let post = |path: &str, body: serde_json::Value, with_csrf: bool| {
        let request = client
            .post(format!("{base}{path}"))
            .header(reqwest::header::COOKIE, &cookie)
            .header(reqwest::header::ORIGIN, &base)
            .json(&body);
        let request = if with_csrf {
            request.header(CSRF_HEADER, &csrf)
        } else {
            request
        };
        request.send()
    };
    let socket_ticket = |target: &'static str| {
        let ticket = post(
            "/api/v1/socket-ticket",
            serde_json::json!({ "target": target }),
            true,
        );
        async move {
            let response = ticket.await.unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            let body: serde_json::Value = response.json().await.unwrap();
            body["ticket"].as_str().expect("socket ticket").to_owned()
        }
    };

    // An approval receipt needs the session's CSRF value like any other cookie write.
    let digest = "a".repeat(64);
    let approval = serde_json::json!({ "op": "land", "targetDigest": digest });
    assert_eq!(
        post("/api/v1/approvals/issue", approval.clone(), false)
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    assert_eq!(
        post("/api/v1/approvals/issue", approval, true)
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );

    for target in [
        crate::remote::dag_api::DAG_SOCKET_TARGET,
        crate::remote::exec_api::EXEC_SOCKET_TARGET,
        crate::remote::tcp_forward::TCP_FORWARD_TARGET,
        crate::remote::ssh_server::SSH_TARGET,
        crate::remote::cloud_socket::SOCKET_FORWARD_TARGET,
    ] {
        let ticket = socket_ticket(target).await;
        let redeemed = machine_socket_device(
            &state,
            &HeaderMap::new(),
            Some(ticket.as_str()),
            None,
            target,
        )
        .await
        .expect("a browser-session ticket redeems as its live device");
        assert_eq!(redeemed.id, device.id, "{target}");
        let replayed = machine_socket_device(
            &state,
            &HeaderMap::new(),
            Some(ticket.as_str()),
            None,
            target,
        )
        .await
        .unwrap_err();
        assert_eq!(
            replayed.0,
            StatusCode::UNAUTHORIZED,
            "{target} ticket replay"
        );
    }

    let pending = socket_ticket(crate::remote::dag_api::DAG_SOCKET_TARGET).await;
    state.auth_manager.revoke_device(&device.id).unwrap();
    let revoked = machine_socket_device(
        &state,
        &HeaderMap::new(),
        Some(pending.as_str()),
        None,
        crate::remote::dag_api::DAG_SOCKET_TARGET,
    )
    .await
    .unwrap_err();
    assert_eq!(
        revoked.0,
        StatusCode::UNAUTHORIZED,
        "a revoked device's ticket fails closed"
    );

    server.abort();
}

#[test]
fn resolved_gateway_port_prefers_bound_address_over_default_config_port() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(RemoteGatewayState::new_with_paths(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
        Some(dir.path().join("remote-config.json")),
        Some(dir.path().join("remote-auth.json")),
    ));
    assert_eq!(
        resolved_gateway_port(&state),
        crate::remote::state::REMOTE_GATEWAY_PORT
    );

    *state.bound_address.write() = Some("127.0.0.1:43951".to_string());
    assert_eq!(resolved_gateway_port(&state), 43951);
    assert_eq!(attach_router_deps(&state).gateway_addr, "127.0.0.1:43951");
}

#[tokio::test]
async fn loopback_only_server_on_non_default_port_routes_attach_exchange_to_bound_port() {
    use base64::Engine as _;

    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(RemoteGatewayState::new_with_paths(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
        Some(dir.path().join("remote-config.json")),
        Some(dir.path().join("remote-auth.json")),
    ));
    assert_eq!(
        state.config.read().port,
        crate::remote::state::REMOTE_GATEWAY_PORT
    );
    assert_eq!(state.config.read().mode, RemoteNetworkMode::Off);

    let (handle, addr) = start_loopback_only_remote_server(Arc::clone(&state), 0)
        .await
        .expect("loopback-only grant server binds an ephemeral port");
    assert_ne!(addr.port(), crate::remote::state::REMOTE_GATEWAY_PORT);
    // Saved config stays untouched while the attach router targets the actual bound port.
    assert_eq!(
        state.config.read().port,
        crate::remote::state::REMOTE_GATEWAY_PORT
    );
    assert_eq!(state.config.read().mode, RemoteNetworkMode::Off);
    assert_eq!(resolved_gateway_port(&state), addr.port());

    let deps = attach_router_deps(&state);
    assert_eq!(deps.gateway_addr, format!("127.0.0.1:{}", addr.port()));

    let attach_key = base64::engine::general_purpose::STANDARD.encode([0x42u8; 32]);
    let grant_code = state
        .auth_manager
        .issue_ssh_login_grant(&attach_key)
        .expect("ssh login grant code");

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = client
        .post(format!("http://{}/api/v1/pair/exchange", deps.gateway_addr))
        .json(&serde_json::json!({
            "code": grant_code,
            "deviceName": "ssh-grant-test",
        }))
        .send()
        .await
        .expect("exchange hits the bound loopback-only port");
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    handle.stop();
}
