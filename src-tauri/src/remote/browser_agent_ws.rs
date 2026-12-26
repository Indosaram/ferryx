//! Ticketed WebSocket `/api/v1/browser/agent` (`browserAgentV1`) for driving browser tabs across
//! paired machines.
//!
//! Security & authority contract:
//! - Strictly gated to **Machine + Control** paired devices. View-only devices, phone/mirror
//!   devices, and browser screencast tickets (`/api/v1/browser/{browserId}`) are always refused
//!   with `403 Forbidden`.
//! - Carries the exact same request/response frames (`BrowserCliRequest`/`BrowserCliResponse` and
//!   `AgentRequest`/`AgentResponse`) as the local browser agent endpoint, plus forwarded
//!   controller metadata (`controllerId`, `label`, `grantedScopes`, `sourceMachineId`) recorded
//!   on the target (never secrets, URLs, titles, or page text).
//! - `read`, `interact`, `eval`, navigation, snapshot, screenshot, console, network, dialogs,
//!   downloads, and viewport need no second approval card on the target because a Machine +
//!   Control grant already authorizes running commands on that machine.
//! - High-risk operations (cookie read/write, storage read/write, state export/import, uploads,
//!   file drops, and vault actions) ALWAYS require interactive user approval on every call path:
//!   routed through [`RemoteBrowserApprovalHook`] when installed (Todo 13), through the desktop
//!   approval card when the target has an attached desktop app, or refused with typed
//!   [`APPROVAL_NEEDS_APP`] when the target is headless without an app.
//! - Listing for a Machine + Control caller covers ALL non-private tabs across the machine
//!   (desktop + headless + registry `instances` + asleep `shared_tabs`, NEVER private tabs).
//! - Client-side exchange ([`exchange_browser_agent_ws`]) sends each request once and NEVER
//!   retries on connection loss: a dropped answer stays [`OPERATION_OUTCOME_UNKNOWN`].

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::browser::agent::wire::{AgentRequest, AgentResponse};
use crate::browser::agent::{
    classify_cli, service, ApprovalResolution, BrowserAgentHost, NoEngineBrowserAgentHost, Target,
    ToolId, BROWSER_CLI_REQUEST_INVALID, BROWSER_FORBIDDEN, BROWSER_UNKNOWN_CAPABILITY,
};
pub use crate::browser::agent::APPROVAL_NEEDS_APP;
use crate::browser::model::{BrowserEngine, BrowserProfileId, BrowserSessionSummary};
use crate::daemon::protocol::{InstanceOwner, InstanceState};
use crate::ipc::browser_cli::{BrowserCliRequest, BrowserCliResponse};
use crate::remote::auth::{DeviceAccessScope, DeviceInfo, DevicePermission};
use crate::remote::browser_backend::DesktopScope;
use crate::remote::browser_security::sanitize_public_string;
use crate::remote::headless_browser_backend::is_headless_browser_id;
use crate::remote::server::{extract_token, load_gateway_identity};
pub use crate::remote::server::{
    BROWSER_AGENT_CAPABILITY, BROWSER_AGENT_SOCKET_TARGET, OPERATION_OUTCOME_UNKNOWN,
};
use crate::remote::state::RemoteGatewayState;

/// Maximum WebSocket frame/message size accepted on `/api/v1/browser/agent`.
pub const MAX_BROWSER_AGENT_WS_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Bounded audit history of forwarded browser-agent invocations kept in memory per gateway.
pub const MAX_FORWARDED_CONTROLLER_AUDIT_ENTRIES: usize = 256;

/// Secret-free controller identity and granted scopes forwarded by the calling daemon over
/// `/api/v1/browser/agent`. Never carries controller secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardedController {
    pub controller_id: String,
    pub label: String,
    #[serde(default)]
    pub granted_scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_machine_id: Option<String>,
}

/// Request frame sent over `/api/v1/browser/agent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAgentWsRequest {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller: Option<ForwardedController>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<BrowserCliRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentRequest>,
}

impl BrowserAgentWsRequest {
    pub fn browser(
        request_id: impl Into<String>,
        controller: Option<ForwardedController>,
        request: BrowserCliRequest,
    ) -> Self {
        Self {
            request_id: request_id.into(),
            controller,
            browser: Some(request),
            agent: None,
        }
    }

    pub fn agent(
        request_id: impl Into<String>,
        controller: Option<ForwardedController>,
        request: AgentRequest,
    ) -> Self {
        Self {
            request_id: request_id.into(),
            controller,
            browser: None,
            agent: Some(request),
        }
    }
}

/// Ownership of a tab on a machine (`"desktop"`, `"headless"`, or `"none"` for asleep shared
/// tabs with no active runtime instance).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MachineTabOwner {
    Desktop,
    Headless,
    None,
}

/// Lifecycle state of a tab on a machine (`"live"` or `"asleep"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MachineTabState {
    Live,
    Asleep,
}

/// Unified per-tab inventory entry returned to Machine + Control callers and `browser_list`
/// (`host: "all"`). Never contains private tabs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineTabEntry {
    pub machine_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_label: Option<String>,
    pub tab_id: String,
    pub browser_id: String,
    pub owner: MachineTabOwner,
    pub state: MachineTabState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub is_agent_tab: bool,
    #[serde(default)]
    pub visible: bool,
}

/// Response frame returned over `/api/v1/browser/agent`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAgentWsResponse {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<BrowserCliResponse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentResponse>,
    /// Populated on `List` / `TabList` responses so callers receive `machineId`, `tabId`,
    /// `owner`, and `state` (`live`/`asleep`) alongside `BrowserCliResponse::List`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_tabs: Option<Vec<MachineTabEntry>>,
}

impl BrowserAgentWsResponse {
    pub fn browser_error(
        request_id: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
        details: Option<Value>,
    ) -> Self {
        Self {
            request_id: request_id.into(),
            browser: Some(BrowserCliResponse::Error {
                code: code.into(),
                message: message.into(),
                details,
            }),
            agent: None,
            machine_tabs: None,
        }
    }
}

/// Secret-free audit record captured by the target gateway for each `/api/v1/browser/agent` call.
/// Deliberately omits URLs, titles, page content, cookies, scripts, and secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardedControllerAuditEntry {
    pub timestamp_ms: u64,
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub granted_scopes: Vec<String>,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_code: Option<String>,
}

/// Bounded in-memory audit ring of forwarded browser-agent calls received by a gateway.
#[derive(Debug, Default)]
pub struct ForwardedControllerAudit {
    entries: parking_lot::Mutex<VecDeque<ForwardedControllerAuditEntry>>,
}

impl ForwardedControllerAudit {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, entry: ForwardedControllerAuditEntry) {
        let mut guard = self.entries.lock();
        if guard.len() >= MAX_FORWARDED_CONTROLLER_AUDIT_ENTRIES {
            guard.pop_front();
        }
        guard.push_back(entry);
    }

    pub fn entries(&self) -> Vec<ForwardedControllerAuditEntry> {
        self.entries.lock().iter().cloned().collect()
    }
}

/// Context passed to [`RemoteBrowserApprovalHook`] when a high-risk browser operation arrives on
/// `/api/v1/browser/agent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteBrowserApprovalRequest {
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller: Option<ForwardedController>,
    pub target_is_headless: bool,
}

/// Decision returned by [`RemoteBrowserApprovalHook::authorize`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteBrowserApprovalDecision {
    Approved,
    NeedsApp { message: String },
    Denied { code: String, message: String },
}

/// Approval seam for Todo 13's remote-attested approval route.
///
/// Until Todo 13 installs an implementation that forwards approval prompts to an online machine
/// running the Ferryx desktop app, high-risk operations on a headless target without an app
/// resolve to [`RemoteBrowserApprovalDecision::NeedsApp`] and answer typed [`APPROVAL_NEEDS_APP`].
pub trait RemoteBrowserApprovalHook: Send + Sync + 'static {
    fn authorize<'a>(
        &'a self,
        request: RemoteBrowserApprovalRequest,
    ) -> Pin<Box<dyn Future<Output = RemoteBrowserApprovalDecision> + Send + 'a>>;
}

/// Client-side error returned by [`exchange_browser_agent_ws`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BrowserAgentWsClientError {
    #[error("invalid browser agent request: {0}")]
    InvalidRequest(String),
    #[error("{0}")]
    OutcomeUnknown(String),
}

impl BrowserAgentWsClientError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest(_) => BROWSER_CLI_REQUEST_INVALID,
            Self::OutcomeUnknown(_) => OPERATION_OUTCOME_UNKNOWN,
        }
    }
}

/// Sends one [`BrowserAgentWsRequest`] over an opened WebSocket and awaits its matching
/// [`BrowserAgentWsResponse`].
///
/// **Never retries**: once the request has been sent, any socket close, EOF, malformed frame,
/// or transport error returns [`BrowserAgentWsClientError::OutcomeUnknown`]
/// (`OPERATION_OUTCOME_UNKNOWN`) because the target host may already have applied the operation.
pub async fn exchange_browser_agent_ws<S>(
    socket: &mut S,
    request: &BrowserAgentWsRequest,
) -> Result<BrowserAgentWsResponse, BrowserAgentWsClientError>
where
    S: futures_util::Sink<
            tokio_tungstenite::tungstenite::Message,
            Error = tokio_tungstenite::tungstenite::Error,
        > + futures_util::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
{
    use tokio_tungstenite::tungstenite::Message as WsMsg;
    let text = serde_json::to_string(request)
        .map_err(|error| BrowserAgentWsClientError::InvalidRequest(error.to_string()))?;
    socket
        .send(WsMsg::Text(text.into()))
        .await
        .map_err(|error| {
            BrowserAgentWsClientError::OutcomeUnknown(format!(
                "browser agent socket failed while sending request: {error}"
            ))
        })?;
    loop {
        match socket.next().await {
            Some(Ok(WsMsg::Text(reply))) => {
                let parsed: BrowserAgentWsResponse = serde_json::from_str(&reply).map_err(
                    |error| {
                        BrowserAgentWsClientError::OutcomeUnknown(format!(
                            "malformed browser agent response: {error}"
                        ))
                    },
                )?;
                if parsed.request_id == request.request_id {
                    return Ok(parsed);
                }
            }
            Some(Ok(WsMsg::Ping(payload))) => {
                let _ = socket.send(WsMsg::Pong(payload)).await;
            }
            Some(Ok(WsMsg::Pong(_))) | Some(Ok(WsMsg::Frame(_))) => continue,
            Some(Ok(WsMsg::Close(_))) | None => {
                return Err(BrowserAgentWsClientError::OutcomeUnknown(
                    "browser agent socket closed before an answer arrived; the target host may have applied the operation and it was not retried"
                        .into(),
                ));
            }
            Some(Ok(WsMsg::Binary(_))) => {
                return Err(BrowserAgentWsClientError::OutcomeUnknown(
                    "unexpected binary frame on browser agent socket".into(),
                ));
            }
            Some(Err(error)) => {
                return Err(BrowserAgentWsClientError::OutcomeUnknown(format!(
                    "browser agent socket dropped mid-flight: {error}"
                )));
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct BrowserAgentSocketQuery {
    #[serde(default)]
    ticket: Option<String>,
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Authorizes an upgrade to `GET /api/v1/browser/agent`.
///
/// - Missing or invalid/expired credentials answer `401 Unauthorized`.
/// - Any ticket minted for another route (such as a `/api/v1/browser/{browserId}` screencast
///   ticket) answers `403 Forbidden` and is consumed so it cannot be replayed.
/// - Any device without `Machine` scope AND `Control` permission (including view-only devices
///   and phones/mirror devices) answers `403 Forbidden`.
async fn authenticate_browser_agent_socket(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
    ticket: Option<&str>,
) -> Result<DeviceInfo, (StatusCode, String)> {
    let device = match ticket {
        Some(ticket) => {
            let entry = state.socket_tickets.lock().remove(ticket);
            let Some((token, issued_target, expiry)) = entry else {
                return Err((StatusCode::UNAUTHORIZED, "Invalid or expired ticket".into()));
            };
            if expiry <= unix_now_secs() {
                return Err((StatusCode::UNAUTHORIZED, "Invalid or expired ticket".into()));
            }
            let device = state
                .auth_manager
                .validate_token_async(&token)
                .await
                .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;
            if issued_target != BROWSER_AGENT_SOCKET_TARGET {
                return Err((
                    StatusCode::FORBIDDEN,
                    "BROWSER_AGENT_FORBIDDEN: ticket is not scoped for /api/v1/browser/agent"
                        .into(),
                ));
            }
            device
        }
        None => {
            let token = extract_token(headers)
                .ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
            state
                .auth_manager
                .validate_token_async(&token)
                .await
                .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?
        }
    };

    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err((
            StatusCode::FORBIDDEN,
            "BROWSER_AGENT_FORBIDDEN: /api/v1/browser/agent requires a Machine Control grant"
                .into(),
        ));
    }

    Ok(device)
}

/// `GET /api/v1/browser/agent` — ticketed WebSocket carrying local-equivalent browser-agent
/// frames for paired Machine + Control devices.
pub(super) async fn ws_browser_agent_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Query(query): Query<BrowserAgentSocketQuery>,
) -> Result<Response, (StatusCode, String)> {
    let device =
        authenticate_browser_agent_socket(&state, &headers, query.ticket.as_deref()).await?;
    let mut revocation = state
        .auth_manager
        .device_revocation(&device.id)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    let state = Arc::clone(&state);
    Ok(ws
        .max_message_size(MAX_BROWSER_AGENT_WS_FRAME_BYTES)
        .max_frame_size(MAX_BROWSER_AGENT_WS_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let _awake = state.activity_lease.attach();
            tokio::select! {
                biased;
                _ = revocation.wait_for(|revoked| *revoked) => {}
                _ = serve_browser_agent_socket(socket, state, device) => {}
            }
        }))
}

/// Resolves the [`BrowserAgentHost`] serving this gateway: an explicitly installed host first,
/// then [`DaemonBrowserAgentHost`] wrapping `state.headless_browser()` when compiled with the
/// Chromium engine, and finally [`NoEngineBrowserAgentHost`].
pub(crate) fn resolve_agent_host(state: &RemoteGatewayState) -> Arc<dyn BrowserAgentHost> {
    if let Some(host) = state.browser_agent_host() {
        return host;
    }
    #[cfg(all(
        feature = "desktop",
        any(target_os = "windows", target_os = "macos", target_os = "linux")
    ))]
    if let Some(headless) = state.headless_browser() {
        return Arc::new(crate::browser::agent::DaemonBrowserAgentHost::new(
            headless,
            None,
            service::production_data_dir(),
        ));
    }
    Arc::new(NoEngineBrowserAgentHost::new(None, None))
}

enum ParsedWsFrame {
    Browser {
        request_id: String,
        controller: Option<ForwardedController>,
        request: BrowserCliRequest,
    },
    Agent {
        request_id: String,
        controller: Option<ForwardedController>,
        request: AgentRequest,
    },
}

fn parse_ws_frame(text: &str) -> Result<ParsedWsFrame, BrowserAgentWsResponse> {
    let value: Value = serde_json::from_str(text).map_err(|error| {
        BrowserAgentWsResponse::browser_error(
            String::new(),
            BROWSER_CLI_REQUEST_INVALID,
            format!("invalid JSON frame: {error}"),
            None,
        )
    })?;
    let Some(obj) = value.as_object() else {
        return Err(BrowserAgentWsResponse::browser_error(
            String::new(),
            BROWSER_CLI_REQUEST_INVALID,
            "browser agent frame must be a JSON object",
            None,
        ));
    };
    let request_id = obj
        .get("requestId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let controller = match obj.get("controller") {
        None | Some(Value::Null) => None,
        Some(raw) => Some(serde_json::from_value::<ForwardedController>(raw.clone()).map_err(
            |error| {
                BrowserAgentWsResponse::browser_error(
                    request_id.clone(),
                    BROWSER_CLI_REQUEST_INVALID,
                    format!("invalid forwarded controller metadata: {error}"),
                    None,
                )
            },
        )?),
    };

    if let Some(agent_val) = obj.get("agent").filter(|v| !v.is_null()) {
        let request: AgentRequest = serde_json::from_value(agent_val.clone()).map_err(|error| {
            let op_name = agent_val
                .get("op")
                .and_then(Value::as_str)
                .map(|op| format!("agent:{op}"));
            let is_unknown = error.to_string().contains("unknown variant");
            let code = if is_unknown {
                BROWSER_UNKNOWN_CAPABILITY
            } else {
                BROWSER_CLI_REQUEST_INVALID
            };
            BrowserAgentWsResponse {
                request_id: request_id.clone(),
                browser: None,
                agent: Some(AgentResponse::Error {
                    code: code.to_string(),
                    message: error.to_string(),
                    details: op_name.map(|name| json!({ "capability": name })),
                }),
                machine_tabs: None,
            }
        })?;
        return Ok(ParsedWsFrame::Agent {
            request_id,
            controller,
            request,
        });
    }

    // Accept either structured `{ "browser": { "command": ... } }` or local-endpoint flat
    // `{ "requestId": ..., "command": ... }` frames.
    let browser_val = if let Some(inner) = obj.get("browser").filter(|v| !v.is_null()) {
        inner.clone()
    } else if obj.contains_key("command") {
        let mut stripped = obj.clone();
        stripped.remove("requestId");
        stripped.remove("controller");
        stripped.remove("token");
        Value::Object(stripped)
    } else {
        return Err(BrowserAgentWsResponse::browser_error(
            request_id,
            BROWSER_UNKNOWN_CAPABILITY,
            "browser agent frame missing `browser`, `agent`, or `command`",
            None,
        ));
    };

    let command_name = browser_val
        .get("command")
        .and_then(Value::as_str)
        .map(str::to_string);
    let request: BrowserCliRequest =
        serde_json::from_value(browser_val).map_err(|error| {
            let is_unknown = error.to_string().contains("unknown variant");
            let (code, details) = if is_unknown {
                (
                    BROWSER_UNKNOWN_CAPABILITY,
                    command_name.map(|name| json!({ "capability": name })),
                )
            } else {
                (BROWSER_CLI_REQUEST_INVALID, None)
            };
            BrowserAgentWsResponse::browser_error(
                request_id.clone(),
                code,
                error.to_string(),
                details,
            )
        })?;
    Ok(ParsedWsFrame::Browser {
        request_id,
        controller,
        request,
    })
}

async fn resolve_gateway_machine_id(state: &Arc<RemoteGatewayState>) -> String {
    match load_gateway_identity(Arc::clone(state)).await {
        Ok(identity) if !identity.machine_id.trim().is_empty() => identity.machine_id,
        _ => "local".to_string(),
    }
}

fn is_private_profile_id(profile_id: Option<&str>) -> bool {
    profile_id.is_some_and(|id| {
        let lower = id.trim().to_ascii_lowercase();
        lower == "private" || lower.starts_with("private-")
    })
}

/// Collects ALL non-private tabs on this machine for a Machine + Control caller (desktop tabs
/// across all workspaces + headless tabs + daemon registry `instances` + asleep `shared_tabs`,
/// NEVER private tabs).
pub(crate) async fn collect_machine_tabs(
    state: &Arc<RemoteGatewayState>,
    host: &dyn BrowserAgentHost,
) -> Result<Vec<MachineTabEntry>, crate::remote::browser_backend::RemoteBrowserError> {
    let machine_id = resolve_gateway_machine_id(state).await;
    let mut entries: Vec<MachineTabEntry> = Vec::new();
    let mut by_browser: HashMap<String, usize> = HashMap::new();
    let mut by_tab: HashMap<String, usize> = HashMap::new();

    // 1. Live tabs owned by the active BrowserAgentHost (headless daemon or desktop host).
    let host_tabs = host.list_tabs();
    for session in host_tabs {
        if session.profile_id.is_private() {
            continue;
        }
        let owner = if host.is_headless() || is_headless_browser_id(&session.browser_id) {
            MachineTabOwner::Headless
        } else {
            MachineTabOwner::Desktop
        };
        let tab_state = if session.suspended {
            MachineTabState::Asleep
        } else {
            MachineTabState::Live
        };
        let idx = entries.len();
        by_browser.insert(session.browser_id.clone(), idx);
        by_tab.insert(session.browser_id.clone(), idx);
        entries.push(MachineTabEntry {
            machine_id: machine_id.clone(),
            host_id: None,
            host_label: None,
            tab_id: sanitize_public_string(&session.browser_id),
            browser_id: sanitize_public_string(&session.browser_id),
            owner,
            state: tab_state,
            title: session.title.as_deref().map(sanitize_public_string),
            url: Some(sanitize_public_string(&session.url)),
            profile_id: Some(sanitize_public_string(session.profile_id.as_str())),
            is_agent_tab: false,
            visible: session.visible,
        });
    }

    // 2. Unscoped live sessions from RemoteBrowserBackend (covers all desktop workspaces + headless).
    let unscoped = DesktopScope {
        workspace_id: String::new(),
        worktree_slug: String::new(),
    };
    let backend_result = state.browser_backend().list_sessions(&unscoped).await;
    match backend_result {
        Ok(sessions) => {
            for session in sessions {
                let bid = sanitize_public_string(&session.browser_id);
                if let Some(&idx) = by_browser.get(&bid) {
                    if entries[idx].title.is_none() {
                        entries[idx].title = session.title.as_deref().map(sanitize_public_string);
                    }
                    if entries[idx].url.is_none() {
                        entries[idx].url = session.url.as_deref().map(sanitize_public_string);
                    }
                    entries[idx].visible = entries[idx].visible || session.visible;
                    continue;
                }
                let owner = if is_headless_browser_id(&bid) {
                    MachineTabOwner::Headless
                } else {
                    MachineTabOwner::Desktop
                };
                let idx = entries.len();
                by_browser.insert(bid.clone(), idx);
                by_tab.insert(bid.clone(), idx);
                entries.push(MachineTabEntry {
                    machine_id: machine_id.clone(),
                    host_id: None,
                    host_label: None,
                    tab_id: bid.clone(),
                    browser_id: bid,
                    owner,
                    state: MachineTabState::Live,
                    title: session.title.as_deref().map(sanitize_public_string),
                    url: session.url.as_deref().map(sanitize_public_string),
                    profile_id: None,
                    is_agent_tab: false,
                    visible: session.visible,
                });
            }
        }
        Err(error) => {
            // Preserve 503 BROWSER_UNAVAILABLE when the gateway truly has no browser runtime
            // (no headless backend, no registry, no live host tabs).
            if entries.is_empty()
                && state.headless_browser().is_none()
                && state.browser_registry().is_none()
                && state.browser_agent_host().is_none()
            {
                return Err(error);
            }
        }
    }

    // 3. Daemon-owned browser registry (`instances`, `agent_tabs`, and asleep `shared_tabs`).
    if let Some(registry) = state.browser_registry() {
        if let Ok(snapshot) = registry.get(None).await {
            for inst in snapshot.instances {
                if is_private_profile_id(inst.profile_id.as_deref()) {
                    continue;
                }
                let owner = match inst.owner {
                    InstanceOwner::Desktop => MachineTabOwner::Desktop,
                    InstanceOwner::Headless => MachineTabOwner::Headless,
                };
                let tab_state = match inst.state {
                    InstanceState::Live => MachineTabState::Live,
                    InstanceState::Asleep => MachineTabState::Asleep,
                };
                let bid = sanitize_public_string(&inst.browser_id);
                let tid = sanitize_public_string(&inst.tab_id);
                if let Some(&idx) = by_browser.get(&bid) {
                    entries[idx].tab_id = tid.clone();
                    entries[idx].owner = owner;
                    entries[idx].state = tab_state;
                    entries[idx].is_agent_tab = inst.is_agent_tab;
                    if entries[idx].profile_id.is_none() {
                        entries[idx].profile_id =
                            inst.profile_id.as_deref().map(sanitize_public_string);
                    }
                    if entries[idx].url.is_none() {
                        entries[idx].url = inst.url.as_deref().map(sanitize_public_string);
                    }
                    if entries[idx].title.is_none() {
                        entries[idx].title = inst.title.as_deref().map(sanitize_public_string);
                    }
                    by_tab.insert(tid, idx);
                    continue;
                }
                let idx = entries.len();
                by_browser.insert(bid.clone(), idx);
                by_tab.insert(tid.clone(), idx);
                entries.push(MachineTabEntry {
                    machine_id: machine_id.clone(),
                    host_id: None,
                    host_label: None,
                    tab_id: tid,
                    browser_id: bid,
                    owner,
                    state: tab_state,
                    title: inst.title.as_deref().map(sanitize_public_string),
                    url: inst.url.as_deref().map(sanitize_public_string),
                    profile_id: inst.profile_id.as_deref().map(sanitize_public_string),
                    is_agent_tab: inst.is_agent_tab,
                    visible: false,
                });
            }

            // Shared registry tabs without a live instance appear as `owner: "none"`, `state: "asleep"`.
            if let Some(projected_val) = snapshot.projected {
                if let Ok(projected) = serde_json::from_value::<
                    ferryx_browser::browser::sync::shared_merge::ProjectedBrowserView,
                >(projected_val)
                {
                    for tab in projected.tabs {
                        if is_private_profile_id(Some(&tab.profile_id)) {
                            continue;
                        }
                        let tid = sanitize_public_string(&tab.tab_id);
                        if by_tab.contains_key(&tid) || by_browser.contains_key(&tid) {
                            continue;
                        }
                        let idx = entries.len();
                        by_tab.insert(tid.clone(), idx);
                        by_browser.insert(tid.clone(), idx);
                        entries.push(MachineTabEntry {
                            machine_id: machine_id.clone(),
                            host_id: None,
                            host_label: None,
                            tab_id: tid.clone(),
                            browser_id: tid,
                            owner: MachineTabOwner::None,
                            state: MachineTabState::Asleep,
                            title: (!tab.title.is_empty())
                                .then(|| sanitize_public_string(&tab.title)),
                            url: Some(sanitize_public_string(&tab.url)),
                            profile_id: Some(sanitize_public_string(&tab.profile_id)),
                            is_agent_tab: false,
                            visible: false,
                        });
                    }
                }
            }
        }
    }

    Ok(entries)
}

fn machine_tabs_to_session_summaries(
    host_sessions: Vec<BrowserSessionSummary>,
    machine_tabs: &[MachineTabEntry],
) -> Vec<BrowserSessionSummary> {
    let mut sessions: Vec<BrowserSessionSummary> = host_sessions
        .into_iter()
        .filter(|s| !s.profile_id.is_private())
        .collect();
    for entry in machine_tabs {
        if sessions.iter().any(|s| s.browser_id == entry.browser_id) {
            continue;
        }
        let profile_id = entry
            .profile_id
            .as_deref()
            .and_then(BrowserProfileId::from_id)
            .filter(|p| !p.is_private())
            .unwrap_or(BrowserProfileId::Default);
        sessions.push(BrowserSessionSummary {
            browser_id: entry.browser_id.clone(),
            webview_label: entry.browser_id.clone(),
            workspace_id: None,
            profile_id,
            url: entry.url.clone().unwrap_or_default(),
            title: entry.title.clone(),
            visible: entry.visible,
            engine: BrowserEngine::Chromium,
            zoom_factor: 1.0,
            suspended: entry.state == MachineTabState::Asleep,
        });
    }
    sessions
}

fn response_error_code(response: &BrowserCliResponse) -> Option<String> {
    match response {
        BrowserCliResponse::Error { code, .. } => Some(code.clone()),
        _ => None,
    }
}

fn record_audit(
    state: &RemoteGatewayState,
    device: &DeviceInfo,
    controller: Option<&ForwardedController>,
    tool: impl Into<String>,
    outcome_code: Option<String>,
) {
    state
        .forwarded_controller_audit
        .record(ForwardedControllerAuditEntry {
            timestamp_ms: unix_now_ms(),
            device_id: device.id.clone(),
            source_machine_id: controller.and_then(|c| c.source_machine_id.clone()),
            controller_id: controller.map(|c| c.controller_id.clone()),
            label: controller.map(|c| c.label.clone()),
            granted_scopes: controller
                .map(|c| c.granted_scopes.clone())
                .unwrap_or_default(),
            tool: tool.into(),
            outcome_code,
        });
}

async fn authorize_high_risk_operation(
    state: &RemoteGatewayState,
    host: &Arc<dyn BrowserAgentHost>,
    device: &DeviceInfo,
    controller: Option<&ForwardedController>,
    tool: ToolId,
    browser_id: Option<&str>,
    target_origin: Option<String>,
    file_path: Option<&str>,
) -> Result<(), (String, String, Option<Value>)> {
    let approval_req = RemoteBrowserApprovalRequest {
        tool: tool.as_str().to_string(),
        browser_id: browser_id.map(str::to_string),
        target_origin,
        file_path: file_path.map(str::to_string),
        device_id: device.id.clone(),
        controller: controller.cloned(),
        target_is_headless: host.is_headless(),
    };

    if host.is_headless() {
        if let Some(hook) = state.remote_browser_approval_hook() {
            return match hook.authorize(approval_req).await {
                RemoteBrowserApprovalDecision::Approved => Ok(()),
                RemoteBrowserApprovalDecision::NeedsApp { message } => Err((
                    APPROVAL_NEEDS_APP.to_string(),
                    message,
                    Some(json!({ "tool": tool.as_str() })),
                )),
                RemoteBrowserApprovalDecision::Denied { code, message } => {
                    Err((code, message, Some(json!({ "tool": tool.as_str() }))))
                }
            };
        }
        return Err((
            APPROVAL_NEEDS_APP.to_string(),
            format!(
                "{} requires interactive user approval and this host has no attached desktop app",
                tool.as_str()
            ),
            Some(json!({ "tool": tool.as_str() })),
        ));
    }

    match service::request_and_await_remote_approval(
        Arc::clone(host),
        controller.map(|c| c.controller_id.as_str()),
        tool,
        file_path,
    )
    .await
    {
        Ok(ApprovalResolution::ApproveOnce | ApprovalResolution::ApprovePersistent) => Ok(()),
        Ok(ApprovalResolution::Expired) => Err((
            BROWSER_FORBIDDEN.to_string(),
            format!("approval request for {} expired", tool.as_str()),
            Some(json!({ "tool": tool.as_str(), "resolution": "expired" })),
        )),
        Ok(_) => Err((
            BROWSER_FORBIDDEN.to_string(),
            format!("approval request for {} was denied", tool.as_str()),
            Some(json!({ "tool": tool.as_str(), "resolution": "deny" })),
        )),
        Err(error) => Err((
            BROWSER_FORBIDDEN.to_string(),
            error.message,
            Some(json!({ "tool": tool.as_str() })),
        )),
    }
}

async fn execute_browser_ws_request(
    state: &Arc<RemoteGatewayState>,
    host: &Arc<dyn BrowserAgentHost>,
    device: &DeviceInfo,
    request_id: String,
    controller: Option<ForwardedController>,
    mut request: BrowserCliRequest,
) -> BrowserAgentWsResponse {
    let classification = match classify_cli(&request) {
        Ok(classification) => classification,
        Err(error) => {
            let code = error.code().to_string();
            record_audit(
                state,
                device,
                controller.as_ref(),
                "unknown",
                Some(code.clone()),
            );
            return BrowserAgentWsResponse::browser_error(
                request_id,
                code,
                error.to_string(),
                Some(error.details()),
            );
        }
    };
    let tool = classification.tool;

    // Never allow local-only internal / editor / attach verbs over the remote agent socket.
    if matches!(
        tool,
        ToolId::RemoteAttach | ToolId::OpenFile | ToolId::OpenInboundUrl
    ) {
        record_audit(
            state,
            device,
            controller.as_ref(),
            tool.as_str(),
            Some(BROWSER_FORBIDDEN.to_string()),
        );
        return BrowserAgentWsResponse::browser_error(
            request_id,
            BROWSER_FORBIDDEN,
            format!("{} is not permitted over /api/v1/browser/agent", tool.as_str()),
            Some(json!({ "tool": tool.as_str() })),
        );
    }

    // Resolve target browser id (if any) and enforce private-tab exclusion.
    let target_browser_id = match &classification.target {
        Target::Browser(id) => Some(id.clone()),
        Target::TabIndex(index) => host
            .list_tabs()
            .into_iter()
            .filter(|s| !s.profile_id.is_private())
            .nth(index.saturating_sub(1))
            .map(|s| s.browser_id),
        Target::Global | Target::Unspecified | Target::Download(_) => None,
    };
    if let Some(browser_id) = target_browser_id.as_deref() {
        if host
            .resolve_tab(browser_id)
            .is_some_and(|tab| tab.is_private)
        {
            record_audit(
                state,
                device,
                controller.as_ref(),
                tool.as_str(),
                Some(BROWSER_FORBIDDEN.to_string()),
            );
            return BrowserAgentWsResponse::browser_error(
                request_id,
                BROWSER_FORBIDDEN,
                "private tabs are never accessible to remote browser agents",
                Some(json!({ "tool": tool.as_str() })),
            );
        }
    }

    // High-risk operations always require explicit interactive user approval on every call path.
    if service::request_requires_remote_approval(&request, tool) {
        let target_origin = target_browser_id
            .as_deref()
            .and_then(|id| host.tab_url(id))
            .and_then(|url| {
                crate::browser::agent::authority::Origin::parse(&url)
                    .ok()
                    .map(|origin| origin.as_str().to_string())
            });
        if let Err((code, message, details)) = authorize_high_risk_operation(
            state,
            host,
            device,
            controller.as_ref(),
            tool,
            target_browser_id.as_deref(),
            target_origin,
            classification.file_path.as_deref(),
        )
        .await
        {
            record_audit(
                state,
                device,
                controller.as_ref(),
                tool.as_str(),
                Some(code.clone()),
            );
            return BrowserAgentWsResponse::browser_error(request_id, code, message, details);
        }
    }

    // Listing for Machine + Control returns ALL non-private tabs across workspaces (including
    // headless tabs, registry instances, and asleep shared tabs), never restricted to the desktop's
    // active workspace scope.
    if matches!(request, BrowserCliRequest::List | BrowserCliRequest::TabList) {
        match collect_machine_tabs(state, host.as_ref()).await {
            Ok(machine_tabs) => {
                let sessions = machine_tabs_to_session_summaries(host.list_tabs(), &machine_tabs);
                record_audit(state, device, controller.as_ref(), tool.as_str(), None);
                return BrowserAgentWsResponse {
                    request_id,
                    browser: Some(BrowserCliResponse::List { sessions }),
                    agent: None,
                    machine_tabs: Some(machine_tabs),
                };
            }
            Err(error) => {
                let (code, message) = match error {
                    crate::remote::browser_backend::RemoteBrowserError::Unavailable(msg) => {
                        ("BROWSER_UNAVAILABLE", msg)
                    }
                    other => ("BROWSER_EXECUTION_FAILED", other.to_string()),
                };
                record_audit(
                    state,
                    device,
                    controller.as_ref(),
                    tool.as_str(),
                    Some(code.to_string()),
                );
                return BrowserAgentWsResponse::browser_error(request_id, code, message, None);
            }
        }
    }

    // When a remote caller omits `--out` on screenshot, choose a safe destination inside this
    // target host's agent screenshot directory (or temp dir when no data dir exists).
    if let BrowserCliRequest::Screenshot { out_path, .. } = &mut request {
        if out_path.trim().is_empty() {
            let generated = crate::browser::agent::authority::new_agent_screenshot_path(None)
                .unwrap_or_else(|_| {
                    std::env::temp_dir()
                        .join(format!("ferryx-remote-shot-{}.png", uuid::Uuid::new_v4()))
                        .to_string_lossy()
                        .into_owned()
                });
            *out_path = generated;
        }
    }

    let response = host.run_tool(request).await;
    let outcome_code = response_error_code(&response);
    record_audit(
        state,
        device,
        controller.as_ref(),
        tool.as_str(),
        outcome_code,
    );
    BrowserAgentWsResponse {
        request_id,
        browser: Some(response),
        agent: None,
        machine_tabs: None,
    }
}

async fn serve_browser_agent_socket(
    mut socket: WebSocket,
    state: Arc<RemoteGatewayState>,
    device: DeviceInfo,
) {
    let host = resolve_agent_host(&state);
    while let Some(incoming) = socket.next().await {
        match incoming {
            Ok(Message::Text(text)) => {
                state.activity_lease.touch();
                let response = match parse_ws_frame(&text) {
                    Ok(ParsedWsFrame::Browser {
                        request_id,
                        controller,
                        request,
                    }) => {
                        execute_browser_ws_request(
                            &state,
                            &host,
                            &device,
                            request_id,
                            controller,
                            request,
                        )
                        .await
                    }
                    Ok(ParsedWsFrame::Agent {
                        request_id,
                        controller,
                        request,
                    }) => {
                        let response =
                            crate::browser::agent::wire::execute(Arc::clone(&host), None, request)
                                .await;
                        let outcome_code = match &response {
                            AgentResponse::Error { code, .. } => Some(code.clone()),
                            _ => None,
                        };
                        record_audit(
                            &state,
                            &device,
                            controller.as_ref(),
                            "browser.agent.control",
                            outcome_code,
                        );
                        BrowserAgentWsResponse {
                            request_id,
                            browser: None,
                            agent: Some(response),
                            machine_tabs: None,
                        }
                    }
                    Err(error_response) => error_response,
                };
                let Ok(encoded) = serde_json::to_string(&response) else {
                    break;
                };
                if socket.send(Message::Text(encoded.into())).await.is_err() {
                    break;
                }
            }
            Ok(Message::Ping(payload)) => {
                if socket.send(Message::Pong(payload)).await.is_err() {
                    break;
                }
            }
            Ok(Message::Pong(_)) => {}
            Ok(Message::Binary(_)) => {
                let err = BrowserAgentWsResponse::browser_error(
                    String::new(),
                    BROWSER_CLI_REQUEST_INVALID,
                    "binary frames are not supported on /api/v1/browser/agent",
                    None,
                );
                if let Ok(encoded) = serde_json::to_string(&err) {
                    let _ = socket.send(Message::Text(encoded.into())).await;
                }
            }
            Ok(Message::Close(_)) | Err(_) => break,
        }
    }
}

#[cfg(test)]
#[path = "browser_agent_ws_tests.rs"]
mod tests;
