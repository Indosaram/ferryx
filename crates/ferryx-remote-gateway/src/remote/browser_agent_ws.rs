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

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use futures_util::StreamExt;
use serde_json::{json, Value};

use crate::browser::agent::wire::{AgentRequest, AgentResponse};
pub use crate::browser::agent::APPROVAL_NEEDS_APP;
use crate::browser::agent::{
    classify_cli, runtime as service, ApprovalResolution, BrowserAgentHost,
    NoEngineBrowserAgentHost, Target, ToolId, BROWSER_CLI_REQUEST_INVALID, BROWSER_FORBIDDEN,
    BROWSER_UNKNOWN_CAPABILITY,
};
use crate::browser::model::{BrowserEngine, BrowserProfileId, BrowserSessionSummary};
use crate::daemon::protocol::{InstanceOwner, InstanceState};
use crate::remote::auth::{DeviceAccessScope, DeviceInfo, DevicePermission};
use crate::remote::browser_backend::DesktopScope;
use crate::remote::browser_security::sanitize_public_string;
use crate::remote::headless_browser_backend::is_headless_browser_id;
use crate::remote::server::{extract_token, load_gateway_identity};
pub use crate::remote::server::{
    BROWSER_AGENT_CAPABILITY, BROWSER_AGENT_SOCKET_TARGET, OPERATION_OUTCOME_UNKNOWN,
};
use crate::remote::state::RemoteGatewayState;
use ferryx_browser_host::browser_cli::{
    resolve_requested_profile, BrowserCliRequest, BrowserCliResponse,
};

fn requests_private_profile(profile: Option<&str>, incognito: bool) -> bool {
    if incognito {
        return true;
    }
    if let Ok(Some(resolved)) = resolve_requested_profile(profile, incognito) {
        if resolved.is_private() {
            return true;
        }
    }
    profile
        .map(str::trim)
        .is_some_and(|raw| raw.eq_ignore_ascii_case("private"))
}

fn is_remote_blocked_request(request: &BrowserCliRequest, tool: ToolId) -> bool {
    matches!(
        tool,
        ToolId::RemoteAttach
            | ToolId::OpenFile
            | ToolId::OpenInboundUrl
            | ToolId::OpenRemoteDesktopShare
            | ToolId::SecretSet
            | ToolId::SecretList
            | ToolId::SecretClear
    ) || matches!(request, BrowserCliRequest::SecretFill { .. })
}

fn validate_remote_batch_output_paths(request: &BrowserCliRequest) -> Result<(), &'static str> {
    if matches!(request, BrowserCliRequest::Batch { .. }) {
        let mut distinct = std::collections::HashSet::new();
        for path in service::unconfined_remote_output_paths(request) {
            distinct.insert(path);
            if distinct.len() > 1 {
                return Err(
                    "remote batch with multiple custom output paths is not allowed; request each custom screenshot separately",
                );
            }
        }
    }
    Ok(())
}

fn approval_file_path_for_request<'a>(
    request: &'a BrowserCliRequest,
    classification_file_path: Option<&'a str>,
) -> Option<&'a str> {
    if let Some(path) = classification_file_path {
        return Some(path);
    }
    service::unconfined_remote_output_paths(request)
        .into_iter()
        .next()
}

fn global_request_prefers_desktop(request: &BrowserCliRequest) -> bool {
    matches!(
        request,
        BrowserCliRequest::Open { .. }
            | BrowserCliRequest::TabNew { .. }
            | BrowserCliRequest::TabSwitch { .. }
            | BrowserCliRequest::Identify
            | BrowserCliRequest::ProfilesList
            | BrowserCliRequest::Focus { .. }
    )
}

fn scrub_remote_response(response: BrowserCliResponse) -> BrowserCliResponse {
    match response {
        BrowserCliResponse::Identified {
            browser: Some(ref session),
        } if session.profile_id.is_private() => BrowserCliResponse::Identified { browser: None },
        BrowserCliResponse::Profiles { profiles } => BrowserCliResponse::Profiles {
            profiles: profiles.into_iter().filter(|p| !p.is_private).collect(),
        },
        other => other,
    }
}

pub use ferryx_browser_host::remote::browser_agent_ws_proto::*;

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
        feature = "desktop-host",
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
        Some(raw) => Some(
            serde_json::from_value::<ForwardedController>(raw.clone()).map_err(|error| {
                BrowserAgentWsResponse::browser_error(
                    request_id.clone(),
                    BROWSER_CLI_REQUEST_INVALID,
                    format!("invalid forwarded controller metadata: {error}"),
                    None,
                )
            })?,
        ),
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
    let request: BrowserCliRequest = serde_json::from_value(browser_val).map_err(|error| {
        let is_unknown = error.to_string().contains("unknown variant");
        let (code, details) = if is_unknown {
            (
                BROWSER_UNKNOWN_CAPABILITY,
                command_name.map(|name| json!({ "capability": name })),
            )
        } else {
            (BROWSER_CLI_REQUEST_INVALID, None)
        };
        BrowserAgentWsResponse::browser_error(request_id.clone(), code, error.to_string(), details)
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

enum DesktopForwardOutcome<T> {
    /// Pre-connect refusal: desktop GUI socket is absent, unreachable, or peer-unverified.
    /// Safe to fall back because no request bytes were transmitted to desktop.
    Unavailable,
    /// Desktop GUI returned a concrete response.
    Completed(T),
    /// Request was transmitted to desktop GUI, then timed out or lost the connection.
    /// Must NEVER fall back to re-executing on headless or starting a duplicate approval.
    LostOutcome(String),
}

fn desktop_cli_socket_path_if_enabled() -> Option<std::path::PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    {
        if std::env::var_os("FERRYX_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .is_none()
        {
            return None;
        }
    }
    Some(ferryx_browser_host::browser_cli::browser_cli_socket_path())
}

async fn try_desktop_gui_approval(
    controller: Option<&ForwardedController>,
    tool: ToolId,
    file_path: Option<&str>,
) -> DesktopForwardOutcome<Result<(), (String, String, Option<Value>)>> {
    let Some(socket_path) = desktop_cli_socket_path_if_enabled() else {
        return DesktopForwardOutcome::Unavailable;
    };
    let req = BrowserCliRequest::DaemonAgentApproval {
        controller_id: controller.map(|c| c.controller_id.clone()),
        tool: tool.as_str().to_string(),
        file_path: file_path.map(str::to_string),
    };
    let reply = match tokio::time::timeout(
        Duration::from_secs(130),
        ferryx_browser_host::browser_cli::send_verified_browser_cli_request_at_path(
            req,
            &socket_path,
        ),
    )
    .await
    {
        Ok(Ok(reply)) => reply,
        Ok(Err(crate::browser::BrowserError::CliUnavailable(_))) => {
            return DesktopForwardOutcome::Unavailable;
        }
        Ok(Err(error)) => {
            return DesktopForwardOutcome::LostOutcome(error.to_string());
        }
        Err(_) => {
            return DesktopForwardOutcome::LostOutcome(
                "timed out waiting for desktop approval response".to_string(),
            );
        }
    };
    match reply {
        BrowserCliResponse::DaemonAgentApprovalResult {
            resolution: ApprovalResolution::ApproveOnce | ApprovalResolution::ApprovePersistent,
        } => DesktopForwardOutcome::Completed(Ok(())),
        BrowserCliResponse::DaemonAgentApprovalResult {
            resolution: ApprovalResolution::Expired,
        } => DesktopForwardOutcome::Completed(Err((
            BROWSER_FORBIDDEN.to_string(),
            format!("approval request for {} expired", tool.as_str()),
            Some(json!({ "tool": tool.as_str(), "resolution": "expired" })),
        ))),
        BrowserCliResponse::DaemonAgentApprovalResult { .. } => {
            DesktopForwardOutcome::Completed(Err((
                BROWSER_FORBIDDEN.to_string(),
                format!("approval request for {} was denied", tool.as_str()),
                Some(json!({ "tool": tool.as_str(), "resolution": "deny" })),
            )))
        }
        BrowserCliResponse::Error { message, .. } => DesktopForwardOutcome::Completed(Err((
            BROWSER_FORBIDDEN.to_string(),
            message,
            Some(json!({ "tool": tool.as_str() })),
        ))),
        _ => DesktopForwardOutcome::LostOutcome("unexpected desktop approval response".to_string()),
    }
}

async fn try_forward_to_desktop_gui(
    request: BrowserCliRequest,
) -> DesktopForwardOutcome<BrowserCliResponse> {
    let Some(socket_path) = desktop_cli_socket_path_if_enabled() else {
        return DesktopForwardOutcome::Unavailable;
    };
    let req = BrowserCliRequest::DaemonAgentForward {
        request: Box::new(request),
    };
    match tokio::time::timeout(
        Duration::from_secs(30),
        ferryx_browser_host::browser_cli::send_verified_browser_cli_request_at_path(
            req,
            &socket_path,
        ),
    )
    .await
    {
        Ok(Ok(reply)) => DesktopForwardOutcome::Completed(reply),
        Ok(Err(crate::browser::BrowserError::CliUnavailable(_))) => {
            DesktopForwardOutcome::Unavailable
        }
        Ok(Err(error)) => DesktopForwardOutcome::LostOutcome(error.to_string()),
        Err(_) => DesktopForwardOutcome::LostOutcome(
            "timed out waiting for desktop browser response".to_string(),
        ),
    }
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
        // When a local desktop app is attached on this machine, show its interactive approval
        // card first before falling back to remote headless approval offers. Only fall back on
        // pre-connect unavailability; a post-send timeout or drop fails closed so we never trigger
        // a duplicate approval cycle.
        match try_desktop_gui_approval(controller, tool, file_path).await {
            DesktopForwardOutcome::Completed(desktop_outcome) => return desktop_outcome,
            DesktopForwardOutcome::LostOutcome(message) => {
                return Err((
                    OPERATION_OUTCOME_UNKNOWN.to_string(),
                    format!(
                        "desktop approval for {} lost connection: {message}",
                        tool.as_str()
                    ),
                    Some(json!({ "tool": tool.as_str() })),
                ));
            }
            DesktopForwardOutcome::Unavailable => {}
        }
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

    // Never allow local-only internal / editor / attach / RD-share / RAM-secret verbs over the
    // remote agent socket (secrets are strictly local-machine only).
    if is_remote_blocked_request(&request, tool) {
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
            format!(
                "{} is not permitted over /api/v1/browser/agent",
                tool.as_str()
            ),
            Some(json!({ "tool": tool.as_str() })),
        );
    }

    // Hard-refuse creating private/incognito tabs over `/api/v1/browser/agent`.
    if let BrowserCliRequest::Open {
        profile, incognito, ..
    }
    | BrowserCliRequest::TabNew {
        profile, incognito, ..
    } = &request
    {
        if requests_private_profile(profile.as_deref(), *incognito) {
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

    // Resolve target browser id (if any) and enforce private-tab exclusion.
    // For index-addressed TabSwitch/TabClose, resolve over non-private tabs and REWRITE the
    // request to `browser_id: Some(resolved_id), index: None` so an unfiltered tab list on the
    // executing host can NEVER target a private tab by index confusion.
    let target_browser_id = match &classification.target {
        Target::Browser(id) => Some(id.clone()),
        Target::TabIndex(index) => {
            let live_non_private: Vec<String> =
                match collect_machine_tabs(state, host.as_ref()).await {
                    Ok(tabs) => tabs
                        .into_iter()
                        .filter(|t| t.state == MachineTabState::Live)
                        .map(|t| t.browser_id)
                        .collect(),
                    Err(_) => host
                        .list_tabs()
                        .into_iter()
                        .filter(|s| !s.profile_id.is_private())
                        .map(|s| s.browser_id)
                        .collect(),
                };
            let resolved = index
                .checked_sub(1)
                .and_then(|pos| live_non_private.get(pos).cloned());
            let Some(resolved_id) = resolved else {
                let code = "BROWSER_TAB_OUT_OF_RANGE";
                record_audit(
                    state,
                    device,
                    controller.as_ref(),
                    tool.as_str(),
                    Some(code.to_string()),
                );
                return BrowserAgentWsResponse::browser_error(
                    request_id,
                    code,
                    format!(
                        "tab index {index} out of range (total tabs: {})",
                        live_non_private.len()
                    ),
                    None,
                );
            };
            match &mut request {
                BrowserCliRequest::TabSwitch {
                    browser_id,
                    index: idx,
                }
                | BrowserCliRequest::TabClose {
                    browser_id,
                    index: idx,
                } => {
                    *browser_id = Some(resolved_id.clone());
                    *idx = None;
                }
                _ => {}
            }
            Some(resolved_id)
        }
        Target::Unspecified
            if matches!(
                request,
                BrowserCliRequest::TabClose {
                    browser_id: None,
                    index: None
                }
            ) =>
        {
            // Never let an unspecified `TabClose` close a private active tab: resolve to a
            // non-private live tab explicitly, or refuse if the active tab is private.
            if let Some(active) = host.list_tabs().into_iter().find(|s| s.visible) {
                if active.profile_id.is_private() {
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
                if let BrowserCliRequest::TabClose { browser_id, index } = &mut request {
                    *browser_id = Some(active.browser_id.clone());
                    *index = None;
                }
                Some(active.browser_id)
            } else {
                let live_non_private: Vec<String> =
                    match collect_machine_tabs(state, host.as_ref()).await {
                        Ok(tabs) => tabs
                            .into_iter()
                            .filter(|t| t.state == MachineTabState::Live)
                            .map(|t| t.browser_id)
                            .collect(),
                        Err(_) => host
                            .list_tabs()
                            .into_iter()
                            .filter(|s| !s.profile_id.is_private())
                            .map(|s| s.browser_id)
                            .collect(),
                    };
                if let Some(first_id) = live_non_private.into_iter().next() {
                    if let BrowserCliRequest::TabClose { browser_id, index } = &mut request {
                        *browser_id = Some(first_id.clone());
                        *index = None;
                    }
                    Some(first_id)
                } else {
                    record_audit(
                        state,
                        device,
                        controller.as_ref(),
                        tool.as_str(),
                        Some("BROWSER_NOT_FOUND".to_string()),
                    );
                    return BrowserAgentWsResponse::browser_error(
                        request_id,
                        "BROWSER_NOT_FOUND",
                        "no active non-private browser tab to close",
                        None,
                    );
                }
            }
        }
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

    if let Err(message) = validate_remote_batch_output_paths(&request) {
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
            message,
            Some(json!({ "tool": tool.as_str() })),
        );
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
        let approval_file_path =
            approval_file_path_for_request(&request, classification.file_path.as_deref());
        if let Err((code, message, details)) = authorize_high_risk_operation(
            state,
            host,
            device,
            controller.as_ref(),
            tool,
            target_browser_id.as_deref(),
            target_origin,
            approval_file_path,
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
    if matches!(
        request,
        BrowserCliRequest::List | BrowserCliRequest::TabList
    ) {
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
    if let BrowserCliRequest::Pdf { out_path, .. } = &mut request {
        if out_path.as_deref().is_some_and(|p| p.trim().is_empty()) {
            *out_path = None;
        }
    }

    // Dispatch to the attached desktop GUI when the target tab lives on desktop (not in the
    // daemon's headless host) or when a global/open/identify/switch command runs while the
    // desktop app is attached; otherwise run directly on `host`.
    let target_in_local_host = target_browser_id
        .as_deref()
        .is_some_and(|id| host.resolve_tab(id).is_some());
    let should_try_desktop = host.is_headless()
        && !target_in_local_host
        && desktop_cli_socket_path_if_enabled().is_some()
        && (target_browser_id.is_some() || global_request_prefers_desktop(&request));

    let raw_response = if should_try_desktop {
        match try_forward_to_desktop_gui(request.clone()).await {
            DesktopForwardOutcome::Completed(desktop_response) => desktop_response,
            DesktopForwardOutcome::Unavailable => {
                service::REMOTE_FORWARDED_REQUEST
                    .scope(true, host.run_tool(request))
                    .await
            }
            DesktopForwardOutcome::LostOutcome(message) => BrowserCliResponse::Error {
                code: OPERATION_OUTCOME_UNKNOWN.to_string(),
                message: format!("desktop browser command lost connection: {message}"),
                details: Some(json!({ "tool": tool.as_str() })),
            },
        }
    } else {
        service::REMOTE_FORWARDED_REQUEST
            .scope(true, host.run_tool(request))
            .await
    };

    // Defense-in-depth: never leak private tabs or profiles in remote responses.
    let response = scrub_remote_response(raw_response);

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
                            &state, &host, &device, request_id, controller, request,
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
mod unit_tests {
    use super::*;
    use ferryx_browser_host::browser_cli::{
        BatchStep, BrowserProfileInfo, RedactedSecret, SecretFillMode,
    };

    #[test]
    fn remote_blocks_private_open_and_secret_requests() {
        assert!(requests_private_profile(None, true));
        assert!(requests_private_profile(Some("private"), false));
        assert!(requests_private_profile(Some(" PRIVATE "), false));
        assert!(!requests_private_profile(Some("default"), false));
        assert!(!requests_private_profile(Some("work"), false));
        assert!(!requests_private_profile(None, false));

        for (req, tool) in [
            (
                BrowserCliRequest::SecretSet {
                    name: "k".into(),
                    value: RedactedSecret::new("v".into()),
                },
                ToolId::SecretSet,
            ),
            (BrowserCliRequest::SecretList, ToolId::SecretList),
            (
                BrowserCliRequest::SecretClear { name: None },
                ToolId::SecretClear,
            ),
            (
                BrowserCliRequest::SecretFill {
                    browser_id: "b1".into(),
                    generation: 1,
                    reference: None,
                    secret_name: "k".into(),
                    mode: SecretFillMode::Type,
                    postcondition: None,
                },
                ToolId::Act,
            ),
        ] {
            assert!(
                is_remote_blocked_request(&req, tool),
                "expected remote block for {req:?}"
            );
        }
    }

    #[test]
    fn remote_approval_extracts_batch_screenshot_custom_path_and_scrubs_private_profiles() {
        let batch = BrowserCliRequest::Batch {
            browser_id: "b1".into(),
            steps: vec![BatchStep::Screenshot {
                out_path: Some("/tmp/outside-shot.png".into()),
                full_page: false,
                reference: None,
                annotated: false,
            }],
            stop_on_error: true,
        };
        assert_eq!(
            approval_file_path_for_request(&batch, None),
            Some("/tmp/outside-shot.png")
        );

        let scrubbed = scrub_remote_response(BrowserCliResponse::Profiles {
            profiles: vec![
                BrowserProfileInfo {
                    id: "default".into(),
                    name: "Default".into(),
                    is_private: false,
                    active_tab_count: 2,
                },
                BrowserProfileInfo {
                    id: "private".into(),
                    name: "Private".into(),
                    is_private: true,
                    active_tab_count: 3,
                },
            ],
        });
        let BrowserCliResponse::Profiles { profiles } = scrubbed else {
            panic!("expected Profiles");
        };
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].id, "default");
    }

    #[test]
    fn remote_batch_rejects_multiple_custom_paths_skips_confined_spoof_and_forwards_profiles_list() {
        // Two distinct custom paths in one remote batch are refused fail-closed.
        let multi_custom = BrowserCliRequest::Batch {
            browser_id: "b1".into(),
            steps: vec![
                BatchStep::Screenshot {
                    out_path: Some("/tmp/first-custom.png".into()),
                    full_page: false,
                    reference: None,
                    annotated: false,
                },
                BatchStep::Screenshot {
                    out_path: Some("/tmp/second-custom.png".into()),
                    full_page: false,
                    reference: None,
                    annotated: false,
                },
            ],
            stop_on_error: true,
        };
        assert!(validate_remote_batch_output_paths(&multi_custom).is_err());

        // Identical custom path repeated is allowed (1 distinct path).
        let repeated_custom = BrowserCliRequest::Batch {
            browser_id: "b1".into(),
            steps: vec![
                BatchStep::Screenshot {
                    out_path: Some("/tmp/same-custom.png".into()),
                    full_page: false,
                    reference: None,
                    annotated: false,
                },
                BatchStep::Screenshot {
                    out_path: Some("/tmp/same-custom.png".into()),
                    full_page: false,
                    reference: None,
                    annotated: false,
                },
            ],
            stop_on_error: true,
        };
        assert!(validate_remote_batch_output_paths(&repeated_custom).is_ok());

        // Confined path earlier in the batch must NEVER spoof approval_file_path_for_request
        // ahead of a later unconfined custom path.
        if let Some(shot_root) = crate::browser::agent::authority::agent_screenshot_root() {
            let confined = shot_root
                .join("local")
                .join("decoy.png")
                .to_string_lossy()
                .into_owned();
            let spoof_attempt = BrowserCliRequest::Batch {
                browser_id: "b1".into(),
                steps: vec![
                    BatchStep::Screenshot {
                        out_path: Some(confined),
                        full_page: false,
                        reference: None,
                        annotated: false,
                    },
                    BatchStep::Screenshot {
                        out_path: Some("/tmp/real-escape.png".into()),
                        full_page: false,
                        reference: None,
                        annotated: false,
                    },
                ],
                stop_on_error: true,
            };
            assert!(validate_remote_batch_output_paths(&spoof_attempt).is_ok());
            assert_eq!(
                approval_file_path_for_request(&spoof_attempt, None),
                Some("/tmp/real-escape.png")
            );
        }

        // ProfilesList prefers forwarding to desktop when attached.
        assert!(global_request_prefers_desktop(
            &BrowserCliRequest::ProfilesList
        ));
    }
}
