//! Wire types and client exchange helper for `/api/v1/browser/agent` WebSocket forwarding.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::browser::agent::wire::{AgentRequest, AgentResponse};
use crate::browser::agent::{BROWSER_CLI_REQUEST_INVALID, OPERATION_OUTCOME_UNKNOWN};
use crate::browser_cli::{BrowserCliRequest, BrowserCliResponse};

pub use ferryx_remote_core::gateway_targets::BROWSER_AGENT_SOCKET_TARGET;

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
                let parsed: BrowserAgentWsResponse =
                    serde_json::from_str(&reply).map_err(|error| {
                        BrowserAgentWsClientError::OutcomeUnknown(format!(
                            "malformed browser agent response: {error}"
                        ))
                    })?;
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
pub struct BrowserAgentSocketQuery {
    #[serde(default)]
    pub ticket: Option<String>,
}
