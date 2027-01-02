//! Route, authority, no-retry, approval-gate, tab-scope, and legacy-fallback tests for
//! `/api/v1/browser/agent` (`browserAgentV1`).

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::{oneshot, Notify};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMsg;

use super::*;
use crate::browser::adoption::BrowserAdoption;
use crate::browser::agent::host::{BrowserAgentHost, HostFuture, ResolvedTab};
use crate::browser::agent::{BROWSER_FORBIDDEN, BROWSER_UNKNOWN_CAPABILITY};
use crate::browser::manager::BrowserManager;
use crate::browser::model::{
    BrowserEngine, BrowserProfileId, BrowserSessionSummary, CreateBrowserRequest,
};
use crate::browser::remote_driver::RemoteDriverBroker;
use crate::browser::remote_service::BrowserRemoteService;
use crate::daemon::browser_registry::BrowserRegistryService;
use crate::daemon::protocol::{
    BrowserRegistryOp, BrowserRegistryTabSection, DaemonResponse, InstanceOwner, InstanceState,
    TabInstance,
};
use crate::ipc::browser_cli::{BrowserCliRequest, BrowserCliResponse, BrowserVaultCliAction};
use crate::paired_host::service::PairedHostService;
use crate::remote::auth::{DeviceAccessScope, DevicePermission};
use crate::remote::browser_agent_ws::*;
use crate::remote::browser_backend::InProcessBrowserServiceBackend;
use crate::remote::browser_command_service::forward_browser_agent;
use crate::remote::protocol::RemoteActiveDesktopSelection;
use crate::remote::server::create_remote_router;
use crate::remote::state::RemoteGatewayState;
use crate::terminal::TerminalService;
use crate::worktree::WorkspaceRegistry;
use ferryx_paired_host_runtime::test_e2e_relay::MockE2eRelay;

struct TestGateway {
    state: Arc<RemoteGatewayState>,
    addr: std::net::SocketAddr,
    base: String,
    http: reqwest::Client,
    stop: Option<oneshot::Sender<()>>,
    _tempdir: tempfile::TempDir,
}

impl Drop for TestGateway {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl TestGateway {
    async fn start(state_setup: impl FnOnce(&Arc<RemoteGatewayState>, &std::path::Path)) -> Self {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let auth_path = tempdir.path().join("auth.json");
        let state = Arc::new(RemoteGatewayState::new_with_paths(
            Arc::new(TerminalService::default()),
            WorkspaceRegistry::new(),
            None,
            Some(auth_path),
        ));
        state_setup(&state, tempdir.path());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base = format!("http://{addr}");
        let router = create_remote_router(Arc::clone(&state));
        let (stop, stopped) = oneshot::channel::<()>();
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
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        Self {
            state,
            addr,
            base,
            http,
            stop: Some(stop),
            _tempdir: tempdir,
        }
    }

    fn issue_token(&self, permission: DevicePermission, scope: DeviceAccessScope) -> String {
        let pin = self
            .state
            .auth_manager
            .issue_test_grant(permission, scope)
            .expect("issue grant");
        self.state
            .auth_manager
            .exchange_pairing_code(&pin, "agent-ws-test")
            .expect("exchange grant")
            .0
    }

    async fn request_ticket(&self, token: &str, target: &str) -> (u16, String) {
        let resp = self
            .http
            .post(format!("{}/api/v1/socket-ticket", self.base))
            .bearer_auth(token)
            .json(&json!({ "target": target }))
            .send()
            .await
            .expect("ticket request");
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        (status, body)
    }

    async fn mint_ticket(&self, token: &str, target: &str) -> String {
        let (status, body) = self.request_ticket(token, target).await;
        assert_eq!(status, 200, "ticket failed for {target}: {body}");
        let parsed: Value = serde_json::from_str(&body).expect("ticket json");
        parsed["ticket"]
            .as_str()
            .expect("ticket string")
            .to_string()
    }
}

/// Fake headless `BrowserAgentHost` recording every executed tool and serving
/// `open`, `list`, `eval`, `screenshot`, `close`, and high-risk ops in memory.
struct FakeHeadlessAgentHost {
    headless: bool,
    tabs: Mutex<HashMap<String, BrowserSessionSummary>>,
    calls: Mutex<Vec<BrowserCliRequest>>,
    next_id: AtomicUsize,
    executions: Arc<AtomicUsize>,
}

impl FakeHeadlessAgentHost {
    fn new(headless: bool) -> Arc<Self> {
        Arc::new(Self {
            headless,
            tabs: Mutex::new(HashMap::new()),
            calls: Mutex::new(Vec::new()),
            next_id: AtomicUsize::new(1),
            executions: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn add_tab(&self, browser_id: &str, url: &str, private: bool, visible: bool) {
        self.tabs.lock().insert(
            browser_id.to_string(),
            BrowserSessionSummary {
                browser_id: browser_id.to_string(),
                webview_label: browser_id.to_string(),
                workspace_id: None,
                profile_id: if private {
                    BrowserProfileId::Private
                } else {
                    BrowserProfileId::Default
                },
                url: url.to_string(),
                title: Some(format!("Tab {browser_id}")),
                visible,
                engine: BrowserEngine::Chromium,
                zoom_factor: 1.0,
                suspended: false,
            },
        );
    }

    fn execution_count(&self) -> usize {
        self.executions.load(Ordering::SeqCst)
    }
}

impl BrowserAgentHost for FakeHeadlessAgentHost {
    fn emit_event(&self, _event: &str, _payload: Value) {}

    fn resolve_tab(&self, browser_id: &str) -> Option<ResolvedTab> {
        let tabs = self.tabs.lock();
        let tab = tabs.get(browser_id)?;
        Some(ResolvedTab {
            browser_id: tab.browser_id.clone(),
            url: tab.url.clone(),
            webview_label: tab.webview_label.clone(),
            generation: 1,
            is_private: tab.profile_id.is_private(),
        })
    }

    fn list_tabs(&self) -> Vec<BrowserSessionSummary> {
        let mut tabs: Vec<_> = self.tabs.lock().values().cloned().collect();
        tabs.sort_by(|a, b| a.browser_id.cmp(&b.browser_id));
        tabs
    }

    fn data_dir(&self) -> Option<PathBuf> {
        None
    }

    fn is_headless(&self) -> bool {
        self.headless
    }

    fn run_tool<'a>(&'a self, request: BrowserCliRequest) -> HostFuture<'a, BrowserCliResponse> {
        Box::pin(async move {
            self.executions.fetch_add(1, Ordering::SeqCst);
            self.calls.lock().push(request.clone());
            match request {
                BrowserCliRequest::Open { url, .. } => {
                    let id = format!("headless-{}", self.next_id.fetch_add(1, Ordering::SeqCst));
                    let summary = BrowserSessionSummary {
                        browser_id: id.clone(),
                        webview_label: id.clone(),
                        workspace_id: None,
                        profile_id: BrowserProfileId::Default,
                        url,
                        title: Some("Opened Page".into()),
                        visible: true,
                        engine: BrowserEngine::Chromium,
                        zoom_factor: 1.0,
                        suspended: false,
                    };
                    self.tabs.lock().insert(id, summary.clone());
                    BrowserCliResponse::Opened {
                        browser: summary,
                        adoption: BrowserAdoption {
                            adopted: Some(false),
                            reason: Some("headless".into()),
                        },
                    }
                }
                BrowserCliRequest::Close { browser_id } => {
                    if self.tabs.lock().remove(&browser_id).is_some() {
                        BrowserCliResponse::Closed
                    } else {
                        BrowserCliResponse::Error {
                            code: "BROWSER_NOT_FOUND".into(),
                            message: format!("tab {browser_id} not found"),
                            details: None,
                        }
                    }
                }
                BrowserCliRequest::TabClose { .. } => BrowserCliResponse::Closed,
                BrowserCliRequest::TabSwitch { .. } => BrowserCliResponse::Navigated,
                BrowserCliRequest::Identify => BrowserCliResponse::Identified {
                    browser: self.list_tabs().into_iter().find(|tab| tab.visible),
                },
                BrowserCliRequest::List | BrowserCliRequest::TabList => BrowserCliResponse::List {
                    sessions: self.list_tabs(),
                },
                BrowserCliRequest::Eval { script, .. } => BrowserCliResponse::Evaluated {
                    result: Some(format!("eval:{script}")),
                    truncated: false,
                },
                BrowserCliRequest::Screenshot { out_path, .. } => {
                    BrowserCliResponse::ScreenshotSaved { path: out_path }
                }
                BrowserCliRequest::Cookies { .. } => BrowserCliResponse::CookieEntries {
                    cookies: Vec::new(),
                },
                BrowserCliRequest::Storage { .. } => {
                    BrowserCliResponse::StorageValue { value: None }
                }
                _ => BrowserCliResponse::Navigated,
            }
        })
    }
}

async fn ws_upgrade_status(url: &str, bearer: Option<&str>) -> u16 {
    let mut req = url.into_client_request().expect("ws request");
    if let Some(token) = bearer {
        req.headers_mut().insert(
            "authorization",
            format!("Bearer {token}").parse().expect("auth header"),
        );
    }
    match tokio_tungstenite::connect_async(req).await {
        Ok((_, resp)) => resp.status().as_u16(),
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => resp.status().as_u16(),
        Err(other) => panic!("unexpected ws error for {url}: {other}"),
    }
}

#[tokio::test]
async fn view_only_and_phone_browser_tickets_get_403_on_browser_agent_and_lack_capability() {
    let host = FakeHeadlessAgentHost::new(true);
    let gw = TestGateway::start(|state, _| {
        state.set_browser_agent_host(host);
    })
    .await;

    let phone_view = gw.issue_token(DevicePermission::View, DeviceAccessScope::Mirror);
    let phone_control = gw.issue_token(DevicePermission::Control, DeviceAccessScope::Mirror);
    let machine_control = gw.issue_token(DevicePermission::Control, DeviceAccessScope::Machine);

    // 1. Capabilities document must NEVER expose browserAgentV1 to view-only or phone/mirror devices.
    for token in [&phone_view, &phone_control] {
        let caps: Value = gw
            .http
            .get(format!("{}/api/v1/capabilities", gw.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let list = caps["capabilities"].as_array().expect("capabilities array");
        assert!(
            !list
                .iter()
                .any(|c| c.as_str() == Some(BROWSER_AGENT_CAPABILITY)),
            "non-machine or view-only device must not see {BROWSER_AGENT_CAPABILITY}: {caps}"
        );
    }

    // 2. Minting a ticket for `/api/v1/browser/agent` fails with 403 for view-only and phone devices.
    for token in [&phone_view, &phone_control] {
        let (status, _) = gw.request_ticket(token, BROWSER_AGENT_SOCKET_TARGET).await;
        assert_eq!(status, StatusCode::FORBIDDEN.as_u16());
    }

    // 3. Presenting a browser screencast ticket (`/api/v1/browser/b1`) of a view-only device,
    //    phone device, OR even a machine Control device to `/api/v1/browser/agent` gets 403!
    for token in [&phone_view, &phone_control, &machine_control] {
        let browser_ticket = gw.mint_ticket(token, "/api/v1/browser/b1").await;
        let status = ws_upgrade_status(
            &format!(
                "ws://{}{BROWSER_AGENT_SOCKET_TARGET}?ticket={browser_ticket}",
                gw.addr
            ),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN.as_u16(),
            "browser screencast ticket must be rejected with 403 on /api/v1/browser/agent"
        );
    }

    // 4. Direct bearer upgrade by view-only or phone device gets 403; unauthenticated gets 401.
    for token in [&phone_view, &phone_control] {
        let status = ws_upgrade_status(
            &format!("ws://{}{BROWSER_AGENT_SOCKET_TARGET}", gw.addr),
            Some(token),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN.as_u16());
    }
    let unauth_status = ws_upgrade_status(
        &format!("ws://{}{BROWSER_AGENT_SOCKET_TARGET}", gw.addr),
        None,
    )
    .await;
    assert_eq!(unauth_status, StatusCode::UNAUTHORIZED.as_u16());
}

#[tokio::test]
async fn machine_control_upgrades_and_executes_open_list_eval_screenshot_close_and_records_controller(
) {
    let host = FakeHeadlessAgentHost::new(true);
    let gw = TestGateway::start(|state, _| {
        state.set_browser_agent_host(host.clone());
    })
    .await;

    let machine_control = gw.issue_token(DevicePermission::Control, DeviceAccessScope::Machine);
    let ticket = gw
        .mint_ticket(&machine_control, BROWSER_AGENT_SOCKET_TARGET)
        .await;

    let (mut ws, resp) = tokio_tungstenite::connect_async(format!(
        "ws://{}{BROWSER_AGENT_SOCKET_TARGET}?ticket={ticket}",
        gw.addr
    ))
    .await
    .expect("machine control upgrade");
    assert_eq!(
        resp.status().as_u16(),
        StatusCode::SWITCHING_PROTOCOLS.as_u16()
    );

    let controller = ForwardedController {
        controller_id: "123e4567-e89b-12d3-a456-426614174000".into(),
        label: "claude-remote".into(),
        granted_scopes: vec!["read".into(), "interact".into(), "eval".into()],
        source_machine_id: Some("m-caller".into()),
    };

    // 1. open
    let opened = exchange_browser_agent_ws(
        &mut ws,
        &BrowserAgentWsRequest::browser(
            "req-open",
            Some(controller.clone()),
            BrowserCliRequest::Open {
                url: "https://example.test/secret-page".into(),
                workspace_id: None,
                worktree_path: None,
                profile: None,
                incognito: false,
            },
        ),
    )
    .await
    .expect("open response");
    let browser_id = match opened.browser {
        Some(BrowserCliResponse::Opened { browser, .. }) => browser.browser_id,
        other => panic!("expected Opened, got {other:?}"),
    };
    assert!(browser_id.starts_with("headless-"));

    // 2. list
    let listed = exchange_browser_agent_ws(
        &mut ws,
        &BrowserAgentWsRequest::browser(
            "req-list",
            Some(controller.clone()),
            BrowserCliRequest::List,
        ),
    )
    .await
    .expect("list response");
    let tabs = listed.machine_tabs.expect("machine_tabs on List");
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].browser_id, browser_id);
    assert_eq!(tabs[0].owner, MachineTabOwner::Headless);
    assert_eq!(tabs[0].state, MachineTabState::Live);

    // 3. eval (needs no second approval card on target!)
    let evaluated = exchange_browser_agent_ws(
        &mut ws,
        &BrowserAgentWsRequest::browser(
            "req-eval",
            Some(controller.clone()),
            BrowserCliRequest::Eval {
                browser_id: browser_id.clone(),
                script: "document.title".into(),
            },
        ),
    )
    .await
    .expect("eval response");
    assert_eq!(
        evaluated.browser,
        Some(BrowserCliResponse::Evaluated {
            result: Some("eval:document.title".into()),
            truncated: false,
        })
    );

    // 4. screenshot (empty out_path uses confined default root -> no interactive approval)
    let shot = exchange_browser_agent_ws(
        &mut ws,
        &BrowserAgentWsRequest::browser(
            "req-shot",
            Some(controller.clone()),
            BrowserCliRequest::Screenshot {
                browser_id: browser_id.clone(),
                out_path: String::new(),
                full_page: false,
                reference: None,
                annotated: false,
            },
        ),
    )
    .await
    .expect("screenshot response");
    match shot.browser {
        Some(BrowserCliResponse::ScreenshotSaved { path }) => {
            assert!(
                path.contains("agent-screenshots") && path.ends_with(".png"),
                "expected confined agent-screenshots path, got {path}"
            );
        }
        other => panic!("expected ScreenshotSaved, got {other:?}"),
    }

    // 5. close
    let closed = exchange_browser_agent_ws(
        &mut ws,
        &BrowserAgentWsRequest::browser(
            "req-close",
            Some(controller.clone()),
            BrowserCliRequest::Close {
                browser_id: browser_id.clone(),
            },
        ),
    )
    .await
    .expect("close response");
    assert_eq!(closed.browser, Some(BrowserCliResponse::Closed));

    // Verify target recorded forwarded controller identity & scopes (and never URLs/scripts).
    let audit = gw.state.forwarded_controller_audit.entries();
    assert_eq!(audit.len(), 5);
    for entry in &audit {
        assert_eq!(
            entry.controller_id.as_deref(),
            Some("123e4567-e89b-12d3-a456-426614174000")
        );
        assert_eq!(entry.label.as_deref(), Some("claude-remote"));
        assert_eq!(
            entry.granted_scopes,
            vec![
                "read".to_string(),
                "interact".to_string(),
                "eval".to_string()
            ]
        );
        assert_eq!(entry.source_machine_id.as_deref(), Some("m-caller"));
        let serialized = serde_json::to_string(entry).unwrap();
        assert!(
            !serialized.contains("secret-page"),
            "audit must not store URLs"
        );
        assert!(
            !serialized.contains("document.title"),
            "audit must not store scripts"
        );
    }
}

#[tokio::test]
async fn unknown_op_returns_typed_browser_unknown_capability() {
    let host = FakeHeadlessAgentHost::new(true);
    let gw = TestGateway::start(|state, _| {
        state.set_browser_agent_host(host);
    })
    .await;

    let machine_control = gw.issue_token(DevicePermission::Control, DeviceAccessScope::Machine);
    let ticket = gw
        .mint_ticket(&machine_control, BROWSER_AGENT_SOCKET_TARGET)
        .await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{}{BROWSER_AGENT_SOCKET_TARGET}?ticket={ticket}",
        gw.addr
    ))
    .await
    .expect("upgrade");

    for (req_id, raw) in [
        (
            "u1",
            r#"{"requestId":"u1","browser":{"command":"teleport"}}"#,
        ),
        ("u2", r#"{"requestId":"u2","command":"beamMeUp"}"#),
        (
            "u3",
            r#"{"requestId":"u3","browser":{"command":"cookies","browserId":"b1","action":"shred"}}"#,
        ),
    ] {
        ws.send(WsMsg::Text(raw.into())).await.unwrap();
        let reply = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let parsed: BrowserAgentWsResponse = serde_json::from_str(&reply).unwrap();
        assert_eq!(parsed.request_id, req_id);
        match parsed.browser {
            Some(BrowserCliResponse::Error { code, .. }) => {
                assert_eq!(
                    code, BROWSER_UNKNOWN_CAPABILITY,
                    "unexpected code for {raw}"
                );
            }
            other => panic!("expected BROWSER_UNKNOWN_CAPABILITY for {raw}, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn mid_flight_ws_drop_returns_operation_outcome_unknown_and_never_retries() {
    let executions = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());

    // Build a WebSocket server that invokes the backend ONCE, notifies us, and then
    // drops the socket BEFORE sending any response frame (simulating a mid-flight drop).
    let exec_counter = Arc::clone(&executions);
    let started_notify = Arc::clone(&started);
    let router = Router::new().route(
        BROWSER_AGENT_SOCKET_TARGET,
        get(move |ws: WebSocketUpgrade| {
            let exec_counter = Arc::clone(&exec_counter);
            let started_notify = Arc::clone(&started_notify);
            async move {
                ws.on_upgrade(move |mut socket| async move {
                    if let Some(Ok(Message::Text(_frame))) = socket.next().await {
                        // Execute side effect ONCE, then drop without sending any reply!
                        exec_counter.fetch_add(1, Ordering::SeqCst);
                        started_notify.notify_one();
                        drop(socket);
                    }
                })
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}{BROWSER_AGENT_SOCKET_TARGET}"))
            .await
            .expect("connect");

    let req = BrowserAgentWsRequest::browser(
        "req-drop",
        None,
        BrowserCliRequest::Open {
            url: "https://example.test/once".into(),
            workspace_id: None,
            worktree_path: None,
            profile: None,
            incognito: false,
        },
    );
    let err = exchange_browser_agent_ws(&mut ws, &req)
        .await
        .expect_err("mid-flight drop must return an error");
    started.notified().await;
    assert_eq!(err.code(), OPERATION_OUTCOME_UNKNOWN);
    assert!(matches!(err, BrowserAgentWsClientError::OutcomeUnknown(_)));
    assert_eq!(
        executions.load(Ordering::SeqCst),
        1,
        "lost answer must NEVER retry the operation"
    );
    server_task.abort();
}

struct ScriptedApprovalHook {
    decision: RemoteBrowserApprovalDecision,
    seen: Arc<Mutex<Vec<RemoteBrowserApprovalRequest>>>,
}

impl RemoteBrowserApprovalHook for ScriptedApprovalHook {
    fn authorize<'a>(
        &'a self,
        request: RemoteBrowserApprovalRequest,
    ) -> Pin<Box<dyn Future<Output = RemoteBrowserApprovalDecision> + Send + 'a>> {
        let decision = self.decision.clone();
        let seen = Arc::clone(&self.seen);
        Box::pin(async move {
            seen.lock().push(request);
            decision
        })
    }
}

#[tokio::test]
async fn high_risk_ops_on_headless_target_without_app_return_approval_needs_app_and_honor_hook() {
    let host = FakeHeadlessAgentHost::new(true);
    let gw = TestGateway::start(|state, _| {
        state.set_browser_agent_host(host.clone());
    })
    .await;

    let machine_control = gw.issue_token(DevicePermission::Control, DeviceAccessScope::Machine);
    let ticket = gw
        .mint_ticket(&machine_control, BROWSER_AGENT_SOCKET_TARGET)
        .await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{}{BROWSER_AGENT_SOCKET_TARGET}?ticket={ticket}",
        gw.addr
    ))
    .await
    .expect("upgrade");

    let high_risk_requests: Vec<(&str, BrowserCliRequest)> = vec![
        (
            "cookies_read",
            BrowserCliRequest::Cookies {
                browser_id: "headless-1".into(),
                action: "get".into(),
                name: None,
                value: None,
                domain: None,
                path: None,
            },
        ),
        (
            "cookies_write",
            BrowserCliRequest::Cookies {
                browser_id: "headless-1".into(),
                action: "set".into(),
                name: Some("sid".into()),
                value: Some("v".into()),
                domain: None,
                path: None,
            },
        ),
        (
            "storage_read",
            BrowserCliRequest::Storage {
                browser_id: "headless-1".into(),
                kind: "local".into(),
                action: "get".into(),
                key: Some("k".into()),
                value: None,
                clear_all: None,
                url: None,
                domain: None,
            },
        ),
        (
            "storage_write",
            BrowserCliRequest::Storage {
                browser_id: "headless-1".into(),
                kind: "session".into(),
                action: "set".into(),
                key: Some("k".into()),
                value: Some("v".into()),
                clear_all: None,
                url: None,
                domain: None,
            },
        ),
        (
            "state_export",
            BrowserCliRequest::StateSave {
                browser_id: "headless-1".into(),
                out_path: "/tmp/state.json".into(),
            },
        ),
        (
            "state_import",
            BrowserCliRequest::StateLoad {
                browser_id: "headless-1".into(),
                in_path: "/tmp/state.json".into(),
            },
        ),
        (
            "upload",
            BrowserCliRequest::Upload {
                browser_id: "headless-1".into(),
                path: "/tmp/doc.pdf".into(),
                reference: "e1".into(),
                generation: Some(1),
            },
        ),
        (
            "vault_list",
            BrowserCliRequest::Vault {
                browser_id: "headless-1".into(),
                action: BrowserVaultCliAction::ListForPage,
            },
        ),
        (
            "vault_fill",
            BrowserCliRequest::Vault {
                browser_id: "headless-1".into(),
                action: BrowserVaultCliAction::Fill {
                    handle: "h1".into(),
                    grant: "g1".into(),
                },
            },
        ),
        (
            "screenshot_custom_path",
            BrowserCliRequest::Screenshot {
                browser_id: "headless-1".into(),
                out_path: "/tmp/remote-shot.png".into(),
                full_page: false,
                reference: None,
                annotated: false,
            },
        ),
        (
            "pdf_custom_path",
            BrowserCliRequest::Pdf {
                browser_id: "headless-1".into(),
                out_path: Some("/tmp/remote-out.pdf".into()),
                format: None,
                landscape: false,
                print_background: true,
            },
        ),
    ];

    for (label, req) in high_risk_requests {
        let resp = exchange_browser_agent_ws(
            &mut ws,
            &BrowserAgentWsRequest::browser(format!("hr-{label}"), None, req),
        )
        .await
        .expect("high risk response");
        match resp.browser {
            Some(BrowserCliResponse::Error { code, .. }) => {
                assert_eq!(
                    code, APPROVAL_NEEDS_APP,
                    "high-risk op `{label}` on headless target must answer {APPROVAL_NEEDS_APP}"
                );
            }
            other => panic!("expected {APPROVAL_NEEDS_APP} for `{label}`, got {other:?}"),
        }
    }
    assert_eq!(
        host.execution_count(),
        0,
        "none of the unapproved high-risk ops may execute"
    );

    // Installing Todo 13's approval seam routes approvals through the hook.
    let seen = Arc::new(Mutex::new(Vec::new()));
    gw.state
        .set_remote_browser_approval_hook(Arc::new(ScriptedApprovalHook {
            decision: RemoteBrowserApprovalDecision::Approved,
            seen: Arc::clone(&seen),
        }));
    let approved = exchange_browser_agent_ws(
        &mut ws,
        &BrowserAgentWsRequest::browser(
            "hr-approved",
            None,
            BrowserCliRequest::Cookies {
                browser_id: "headless-1".into(),
                action: "get".into(),
                name: None,
                value: None,
                domain: None,
                path: None,
            },
        ),
    )
    .await
    .expect("approved response");
    assert_eq!(
        approved.browser,
        Some(BrowserCliResponse::CookieEntries {
            cookies: Vec::new(),
        })
    );
    assert_eq!(host.execution_count(), 1);
    assert_eq!(seen.lock().len(), 1);
    assert!(seen.lock()[0].target_is_headless);
}

#[tokio::test]
async fn machine_control_listing_returns_all_non_private_tabs_while_phone_stays_workspace_scoped() {
    let manager = Arc::new(BrowserManager::new());
    let broker = Arc::new(RemoteDriverBroker::new());
    let service = Arc::new(BrowserRemoteService::new(
        (*manager).clone(),
        Arc::clone(&broker),
    ));
    let backend = Arc::new(InProcessBrowserServiceBackend::new(
        Arc::clone(&service),
        Arc::clone(&manager),
    ));

    // Register 3 tabs: active workspace, another workspace, and a PRIVATE tab in active workspace.
    manager
        .register_session(CreateBrowserRequest {
            browser_id: Some("tab-active".into()),
            workspace_id: Some("ws-active".into()),
            worktree_path: None,
            url: "https://active.example/".into(),
            profile: Some(BrowserProfileId::Default),
            zoom_factor: None,
            bounds: None,
            visible: Some(true),
        })
        .unwrap();
    manager
        .register_session(CreateBrowserRequest {
            browser_id: Some("tab-other-ws".into()),
            workspace_id: Some("ws-other".into()),
            worktree_path: None,
            url: "https://other.example/".into(),
            profile: Some(BrowserProfileId::Named("work".into())),
            zoom_factor: None,
            bounds: None,
            visible: Some(false),
        })
        .unwrap();
    manager
        .register_session(CreateBrowserRequest {
            browser_id: Some("tab-private".into()),
            workspace_id: Some("ws-active".into()),
            worktree_path: None,
            url: "https://private.example/".into(),
            profile: Some(BrowserProfileId::Private),
            zoom_factor: None,
            bounds: None,
            visible: Some(true),
        })
        .unwrap();

    // Create a real daemon BrowserRegistryService with an asleep shared tab + a live headless agent tab.
    let reg_dir = tempfile::tempdir().unwrap();
    let (evt_tx, _evt_rx) = tokio::sync::broadcast::channel(16);
    let registry = Arc::new(BrowserRegistryService::with_broadcast(
        reg_dir.path().to_path_buf(),
        Some("dev-reg".into()),
        evt_tx,
    ));
    registry.try_open_now().await.unwrap();
    registry
        .apply(
            vec![BrowserRegistryOp::OpenTab {
                tab_id: Some("tab-asleep".into()),
                space_id: None,
                profile_id: None,
                section: BrowserRegistryTabSection::Today,
                folder_id: None,
                rank: None,
                url: "https://asleep.example/".into(),
                title: "Asleep Tab".into(),
                favicon_url: None,
                engine_hint: None,
                origin_machine_id: None,
                origin_workspace_key: None,
                page_state: None,
                is_private: false,
            }],
            None,
        )
        .await
        .unwrap();
    registry
        .upsert_instance(TabInstance {
            tab_id: "tab-agent-1".into(),
            browser_id: "headless-agent-1".into(),
            owner: InstanceOwner::Headless,
            state: InstanceState::Live,
            is_agent_tab: true,
            profile_id: Some("default".into()),
            url: Some("https://agent.example/".into()),
            title: Some("Agent Tab".into()),
            updated_at: 1,
        })
        .await
        .unwrap();

    let gw = TestGateway::start(|state, _| {
        state.set_browser_backend(backend);
        state.set_browser_registry(Arc::clone(&registry));
        state.set_active_selection(RemoteActiveDesktopSelection {
            workspace_id: Some("ws-active".into()),
            worktree_slug: Some(String::new()),
            ..Default::default()
        });
    })
    .await;

    let phone = gw.issue_token(DevicePermission::Control, DeviceAccessScope::Mirror);
    let machine = gw.issue_token(DevicePermission::Control, DeviceAccessScope::Machine);

    // 1. Phone (Mirror) stays strictly scoped to active workspace and never sees private tabs.
    let phone_list: Vec<Value> = gw
        .http
        .get(format!("{}/api/v1/browser/sessions", gw.base))
        .bearer_auth(&phone)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let phone_ids: Vec<&str> = phone_list
        .iter()
        .filter_map(|item| item["browserId"].as_str())
        .collect();
    assert_eq!(phone_ids, vec!["tab-active"]);

    // 2. Machine Control sees ALL non-private tabs across workspaces + headless agent + asleep
    //    shared tabs, carrying machineId, tabId, owner, state — and NEVER the private tab.
    let machine_list: Vec<MachineTabEntry> = gw
        .http
        .get(format!("{}/api/v1/browser/sessions", gw.base))
        .bearer_auth(&machine)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let by_id: HashMap<&str, &MachineTabEntry> = machine_list
        .iter()
        .map(|entry| (entry.browser_id.as_str(), entry))
        .collect();
    assert!(
        !by_id.contains_key("tab-private"),
        "private tab must NEVER appear"
    );
    assert_eq!(by_id["tab-active"].owner, MachineTabOwner::Desktop);
    assert_eq!(by_id["tab-active"].state, MachineTabState::Live);
    assert!(!by_id["tab-active"].machine_id.is_empty());
    assert_eq!(by_id["tab-other-ws"].owner, MachineTabOwner::Desktop);
    assert_eq!(by_id["tab-other-ws"].state, MachineTabState::Live);
    assert_eq!(by_id["headless-agent-1"].tab_id, "tab-agent-1");
    assert_eq!(by_id["headless-agent-1"].owner, MachineTabOwner::Headless);
    assert_eq!(by_id["headless-agent-1"].state, MachineTabState::Live);
    assert!(by_id["headless-agent-1"].is_agent_tab);
    assert_eq!(by_id["tab-asleep"].tab_id, "tab-asleep");
    assert_eq!(by_id["tab-asleep"].owner, MachineTabOwner::None);
    assert_eq!(by_id["tab-asleep"].state, MachineTabState::Asleep);
}

#[tokio::test]
async fn fallback_to_legacy_host_subset_when_target_lacks_browser_agent_v1() {
    let legacy_machine_id = "legacy-box";
    let legacy_commands = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_commands = Arc::clone(&legacy_commands);

    // Build an older target gateway that advertises browserRemoteV1 + browserHeadlessV1
    // WITHOUT browserAgentV1.
    let legacy_router = Router::new()
        .route(
            "/api/v1/capabilities",
            get(move || async move {
                Json(json!({
                    "apiVersion": 1,
                    "schemaMajor": crate::remote::machine_protocol::SCHEMA_MAJOR,
                    "schemaFingerprint": crate::remote::machine_protocol::schema_fingerprint(),
                    "daemonEpoch": "1",
                    "machineId": legacy_machine_id,
                    "platform": "linux",
                    "accessScope": "machine",
                    "permission": "control",
                    "capabilities": [
                        crate::remote::server::BROWSER_REMOTE_CAPABILITY,
                        crate::remote::headless_browser_backend::HEADLESS_BROWSER_CAPABILITY
                    ],
                    "limits": { "directoryEntries": 1000, "terminalSessions": 64 }
                }))
            }),
        )
        .route(
            "/api/v1/browser/sessions",
            get(|| async {
                Json(json!([
                    {
                        "browserId": "legacy-b1",
                        "title": "Legacy Tab",
                        "url": "https://legacy.example/",
                        "visible": true
                    }
                ]))
            })
            .post(|| async {
                (
                    StatusCode::CREATED,
                    Json(json!({
                        "browserId": "headless-legacy-2",
                        "title": "Opened Legacy",
                        "url": "https://opened.example/",
                        "visible": true,
                        "profileId": "default"
                    })),
                )
            }),
        )
        .route(
            "/api/v1/browser/sessions/{browserId}",
            delete(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/api/v1/browser/command",
            post(move |Json(body): Json<Value>| {
                let seen = Arc::clone(&seen_commands);
                async move {
                    seen.lock().push(body);
                    Json(json!({ "success": true, "value": {} }))
                }
            }),
        );

    let relay = MockE2eRelay::spawn(legacy_machine_id, legacy_router).await;
    let temp = tempfile::tempdir().unwrap();
    let paired_hosts = PairedHostService::open_test_loopback(temp.path().join("paired"));
    let host_view = relay.pair(&paired_hosts).await;
    let caller_state = Arc::new(RemoteGatewayState::new_with_paths(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
        None,
        Some(temp.path().join("caller-auth.json")),
    ));

    // Pair a local controller so the test is independent of global `require_pairing`.
    const CONTROLLER_SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
    let controller_id = crate::browser::agent::service::with_state_for_test(|state| {
        let now = std::time::Instant::now();
        let id = crate::browser::agent::ControllerId::generate();
        let pairing = state
            .request_pairing(id, "legacy-fallback-test", CONTROLLER_SECRET, now)
            .expect("pairing request");
        state
            .resolve(
                pairing,
                crate::browser::agent::ApprovalResolution::ApproveOnce,
                now,
            )
            .expect("pairing approved");
        id
    });
    let controller_auth = Some(crate::daemon::protocol::DaemonBrowserControllerAuth {
        id: controller_id.to_string(),
        secret: CONTROLLER_SECRET.to_string(),
    });

    // 1. `List` falls back cleanly to legacy GET /api/v1/browser/sessions.
    let list_resp = forward_browser_agent(
        &caller_state,
        &paired_hosts,
        host_view.host_id.clone(),
        serde_json::to_value(BrowserCliRequest::List).unwrap(),
        false,
        controller_auth.clone(),
    )
    .await;
    match list_resp {
        DaemonResponse::BrowserAgentForwardOk {
            response,
            machine_tabs,
        } => {
            let cli: BrowserCliResponse = serde_json::from_value(response).unwrap();
            match cli {
                BrowserCliResponse::List { sessions } => {
                    assert_eq!(sessions.len(), 1);
                    assert_eq!(sessions[0].browser_id, "legacy-b1");
                }
                other => panic!("expected List, got {other:?}"),
            }
            let tabs: Vec<MachineTabEntry> =
                serde_json::from_value(machine_tabs.expect("machine_tabs")).unwrap();
            assert_eq!(tabs.len(), 1);
            assert_eq!(tabs[0].machine_id, legacy_machine_id);
            assert_eq!(tabs[0].tab_id, "legacy-b1");
        }
        other => panic!("expected BrowserAgentForwardOk on legacy List, got {other:?}"),
    }

    // 2. `Navigate` falls back cleanly to legacy POST /api/v1/browser/command.
    let nav_resp = forward_browser_agent(
        &caller_state,
        &paired_hosts,
        host_view.host_id.clone(),
        serde_json::to_value(BrowserCliRequest::Navigate {
            browser_id: "legacy-b1".into(),
            url: "https://legacy.example/next".into(),
        })
        .unwrap(),
        false,
        controller_auth.clone(),
    )
    .await;
    match nav_resp {
        DaemonResponse::BrowserAgentForwardOk { response, .. } => {
            let cli: BrowserCliResponse = serde_json::from_value(response).unwrap();
            assert_eq!(cli, BrowserCliResponse::Navigated);
        }
        other => panic!("expected BrowserAgentForwardOk on legacy Navigate, got {other:?}"),
    }
    assert_eq!(legacy_commands.lock().len(), 1);
    assert_eq!(legacy_commands.lock()[0]["command"], "navigate");

    // 3. `Eval` on a host lacking browserAgentV1 keeps the legacy refusal.
    let eval_resp = forward_browser_agent(
        &caller_state,
        &paired_hosts,
        host_view.host_id.clone(),
        serde_json::to_value(BrowserCliRequest::Eval {
            browser_id: "legacy-b1".into(),
            script: "1+1".into(),
        })
        .unwrap(),
        false,
        controller_auth.clone(),
    )
    .await;
    match eval_resp {
        DaemonResponse::Error { code, .. } => {
            assert_eq!(
                code.as_deref(),
                Some("BROWSER_EVAL_REQUIRES_LOCAL_APPROVAL")
            );
        }
        other => panic!("expected legacy eval refusal, got {other:?}"),
    }

    // 4. `Cookies` on a host lacking browserAgentV1 returns BROWSER_UNSUPPORTED_ON_HOST.
    let cookies_resp = forward_browser_agent(
        &caller_state,
        &paired_hosts,
        host_view.host_id.clone(),
        serde_json::to_value(BrowserCliRequest::Cookies {
            browser_id: "legacy-b1".into(),
            action: "get".into(),
            name: None,
            value: None,
            domain: None,
            path: None,
        })
        .unwrap(),
        false,
        controller_auth,
    )
    .await;
    match cookies_resp {
        DaemonResponse::Error { code, .. } => {
            assert_eq!(code.as_deref(), Some("BROWSER_UNSUPPORTED_ON_HOST"));
        }
        other => panic!("expected BROWSER_UNSUPPORTED_ON_HOST, got {other:?}"),
    }
}

#[tokio::test]
async fn remote_agent_ws_prevents_private_tab_index_confusion_and_identify_leak() {
    let host = FakeHeadlessAgentHost::new(false);
    // Put a private tab at index 0 (visible) and a normal tab at index 1 in the host's list.
    host.add_tab("tab-0-priv", "https://secret.example/login", true, true);
    host.add_tab("tab-1-pub", "https://public.example/home", false, false);

    let gw = TestGateway::start(|state, _| {
        state.set_browser_agent_host(host.clone());
    })
    .await;

    let token = gw.issue_token(DevicePermission::Control, DeviceAccessScope::Machine);
    let ticket = gw.mint_ticket(&token, BROWSER_AGENT_SOCKET_TARGET).await;
    let (mut ws, resp) = tokio_tungstenite::connect_async(format!(
        "ws://{}{BROWSER_AGENT_SOCKET_TARGET}?ticket={ticket}",
        gw.addr
    ))
    .await
    .expect("machine control upgrade");
    assert_eq!(
        resp.status().as_u16(),
        StatusCode::SWITCHING_PROTOCOLS.as_u16()
    );

    // 1. `TabClose { browser_id: None, index: Some(1) }` MUST rewrite to `tab-1-pub` (first
    //    non-private tab), NEVER targeting `tab-0-priv` at raw index 0!
    let close_idx_1 = exchange_browser_agent_ws(
        &mut ws,
        &BrowserAgentWsRequest::browser(
            "priv-idx-close-1",
            None,
            BrowserCliRequest::TabClose {
                browser_id: None,
                index: Some(1),
            },
        ),
    )
    .await
    .expect("close index 1 response");
    assert!(matches!(
        close_idx_1.browser,
        Some(BrowserCliResponse::Closed)
    ));
    let recorded = host.calls.lock().clone();
    assert!(
        matches!(
            recorded.last(),
            Some(BrowserCliRequest::TabClose {
                browser_id: Some(id),
                index: None,
            }) if id == "tab-1-pub"
        ),
        "index=1 must rewrite to non-private tab-1-pub, got {:?}",
        recorded.last()
    );

    // 2. `TabSwitch { browser_id: None, index: Some(2) }` is out of range (only 1 non-private tab).
    let switch_oor = exchange_browser_agent_ws(
        &mut ws,
        &BrowserAgentWsRequest::browser(
            "priv-idx-switch-2",
            None,
            BrowserCliRequest::TabSwitch {
                browser_id: None,
                index: Some(2),
            },
        ),
    )
    .await
    .expect("switch out-of-range response");
    assert!(matches!(
        switch_oor.browser,
        Some(BrowserCliResponse::Error { ref code, .. }) if code == "BROWSER_TAB_OUT_OF_RANGE"
    ));

    // 3. `TabClose { browser_id: None, index: None }` when active tab is private MUST refuse with
    //    BROWSER_FORBIDDEN (never closing the private tab).
    let close_unspec = exchange_browser_agent_ws(
        &mut ws,
        &BrowserAgentWsRequest::browser(
            "priv-unspec-close",
            None,
            BrowserCliRequest::TabClose {
                browser_id: None,
                index: None,
            },
        ),
    )
    .await
    .expect("close unspecified response");
    assert!(matches!(
        close_unspec.browser,
        Some(BrowserCliResponse::Error { ref code, .. }) if code == BROWSER_FORBIDDEN
    ));

    // 4. `Identify` MUST scrub any private tab returned by the host to `browser: None`.
    let identify = exchange_browser_agent_ws(
        &mut ws,
        &BrowserAgentWsRequest::browser("priv-identify", None, BrowserCliRequest::Identify),
    )
    .await
    .expect("identify response");
    assert!(
        matches!(
            identify.browser,
            Some(BrowserCliResponse::Identified { browser: None })
        ),
        "Identify must never return a private tab, got {:?}",
        identify.browser
    );
}
