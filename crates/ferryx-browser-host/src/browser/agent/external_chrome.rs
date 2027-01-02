//! Opt-in, strictly loopback-only (`127.0.0.1`) External Chrome CDP HTTP/WebSocket bridge.
//!
//! Disabled by default behind [`EXTERNAL_CHROME_ENABLED_SETTING_KEY`]
//! (`ferryx.browser.externalChromeEnabled = false`) and configurable loopback port
//! [`EXTERNAL_CHROME_PORT_SETTING_KEY`] (`ferryx.browser.externalChromePort = 9222`).
//!
//! Security invariants:
//! - Every discovery and attach operation fails immediately with [`ExternalChromeError::Disabled`]
//!   unless `config.enabled == true`.
//! - Every HTTP discovery URL (`http://127.0.0.1:<port>/json/list`) and WebSocket debugger URL
//!   (`ws://127.0.0.1:<port>/devtools/...`) MUST resolve to literal IPv4 loopback `127.0.0.1`
//!   without credentials, proxies, or redirects. Non-loopback hosts, DNS names, IPv6/non-127.0.0.1
//!   addresses, and mismatched ports are rejected outright.
//! - Reuses [`super::cdp`] for all CDP request/response framing (`evaluate_params`,
//!   `evaluate_result`, `mouse_click_events`, `key_events`, `screenshot_params`,
//!   `clip_screenshot_params`, `parse_picked_element_payload`) and [`crate::browser::login_handoff`]
//!   + [`crate::browser::sign_in_handoff`] to signal when an external Chrome tab hits an auth wall.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use futures_util::{SinkExt as _, StreamExt as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use url::{Host, Url};

use super::cdp::{self, PickedBoundingRect, PickedElementPayload};
use crate::browser::cookies::ImportedCookie;
use crate::browser::login_handoff::{
    classify_reload_outcome, extract_registrable_domain_from_url, LoginHandoffOutcome,
    LoginHandoffResult, ReloadInspection, POST_RELOAD_INSPECT_SCRIPT,
};
use crate::browser::sign_in_handoff::{self, SignInBlock};
use crate::browser::BrowserError;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

/// Canonical storage/setting key enabling the opt-in external Chrome CDP bridge (default: `false`).
pub const EXTERNAL_CHROME_ENABLED_SETTING_KEY: &str = "ferryx.browser.externalChromeEnabled";
/// Canonical storage/setting key configuring the loopback CDP port (default: `9222`).
pub const EXTERNAL_CHROME_PORT_SETTING_KEY: &str = "ferryx.browser.externalChromePort";
/// Default Chrome `--remote-debugging-port` loopback port.
pub const DEFAULT_EXTERNAL_CHROME_PORT: u16 = 9222;

const HTTP_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CDP_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DISCOVERY_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_SNAPSHOT_TEXT_BYTES: usize = 32 * 1024;
const MAX_SNAPSHOT_ELEMENTS: usize = 200;

fn default_external_chrome_port() -> u16 {
    DEFAULT_EXTERNAL_CHROME_PORT
}

/// User configuration for the opt-in loopback external Chrome CDP bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalChromeConfig {
    /// Explicit opt-in flag (`ferryx.browser.externalChromeEnabled`). Defaults to `false`.
    #[serde(default)]
    pub enabled: bool,
    /// Loopback TCP port (`127.0.0.1:<port>`). Defaults to `9222`.
    #[serde(default = "default_external_chrome_port")]
    pub port: u16,
}

impl Default for ExternalChromeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_EXTERNAL_CHROME_PORT,
        }
    }
}

impl ExternalChromeConfig {
    #[must_use]
    pub const fn enabled_on_port(port: u16) -> Self {
        Self {
            enabled: true,
            port,
        }
    }

    pub fn validate_enabled(&self) -> Result<u16, ExternalChromeError> {
        if !self.enabled {
            return Err(ExternalChromeError::Disabled);
        }
        if self.port == 0 {
            return Err(ExternalChromeError::InvalidPort(self.port));
        }
        Ok(self.port)
    }
}

/// Typed errors produced by the external Chrome CDP bridge.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExternalChromeError {
    #[error(
        "external Chrome CDP bridge is disabled (enable {EXTERNAL_CHROME_ENABLED_SETTING_KEY})"
    )]
    Disabled,
    #[error("invalid external Chrome loopback port: {0}")]
    InvalidPort(u16),
    #[error("external Chrome endpoint must be strictly loopback 127.0.0.1: {0}")]
    NonLoopbackEndpoint(String),
    #[error("invalid external Chrome target discovery JSON: {0}")]
    InvalidTargetList(String),
    #[error("external Chrome HTTP discovery failed: {0}")]
    Http(String),
    #[error("external Chrome WebSocket transport failed: {0}")]
    WebSocket(String),
    #[error("external Chrome CDP operation timed out: {0}")]
    Timeout(&'static str),
    #[error("external Chrome CDP error {code}: {message}")]
    CdpProtocol { code: i64, message: String },
    #[error("external Chrome automation error: {0}")]
    Automation(String),
}

impl From<BrowserError> for ExternalChromeError {
    fn from(error: BrowserError) -> Self {
        Self::Automation(error.to_string())
    }
}

impl From<ExternalChromeError> for IpcError {
    fn from(error: ExternalChromeError) -> Self {
        match &error {
            ExternalChromeError::Disabled => IpcError::new(
                IpcErrorCode::Custom("EXTERNAL_CHROME_DISABLED".into()),
                error.to_string(),
            ),
            ExternalChromeError::InvalidPort(_) => {
                IpcError::new(IpcErrorCode::InvalidArgument, error.to_string())
            }
            ExternalChromeError::NonLoopbackEndpoint(_) => IpcError::new(
                IpcErrorCode::Custom("EXTERNAL_CHROME_NON_LOOPBACK".into()),
                error.to_string(),
            ),
            ExternalChromeError::Timeout(_) => {
                IpcError::new(IpcErrorCode::Timeout, error.to_string())
            }
            ExternalChromeError::InvalidTargetList(_) => {
                IpcError::new(IpcErrorCode::ParseError, error.to_string())
            }
            ExternalChromeError::Http(_) | ExternalChromeError::WebSocket(_) => {
                IpcError::new(IpcErrorCode::BrowserHostUnavailable, error.to_string())
            }
            ExternalChromeError::CdpProtocol { .. } | ExternalChromeError::Automation(_) => {
                IpcError::new(IpcErrorCode::BrowserAutomationFailed, error.to_string())
            }
        }
    }
}

fn ensure_strict_loopback_host(url: &Url, raw: &str) -> Result<u16, ExternalChromeError> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ExternalChromeError::NonLoopbackEndpoint(format!(
            "credentials are not allowed in endpoint '{raw}'"
        )));
    }
    match url.host() {
        Some(Host::Ipv4(ip)) if ip == Ipv4Addr::LOCALHOST => {}
        _ => {
            return Err(ExternalChromeError::NonLoopbackEndpoint(raw.to_string()));
        }
    }
    let port = url.port().filter(|p| *p > 0).ok_or_else(|| {
        ExternalChromeError::NonLoopbackEndpoint(format!("missing port in '{raw}'"))
    })?;
    Ok(port)
}

/// Validates that `raw_url` is strictly an `http://127.0.0.1:<port>/...` endpoint.
pub fn validate_loopback_http_endpoint(raw_url: &str) -> Result<Url, ExternalChromeError> {
    let trimmed = raw_url.trim();
    let parsed = Url::parse(trimmed)
        .map_err(|_| ExternalChromeError::NonLoopbackEndpoint(trimmed.to_string()))?;
    if parsed.scheme() != "http" {
        return Err(ExternalChromeError::NonLoopbackEndpoint(format!(
            "expected http:// scheme, got '{}'",
            parsed.scheme()
        )));
    }
    ensure_strict_loopback_host(&parsed, trimmed)?;
    Ok(parsed)
}

/// Validates that `raw_url` is strictly a `ws://127.0.0.1:<port>/devtools/...` endpoint.
/// When `expected_port` is `Some(port)`, the WebSocket port MUST match it.
pub fn validate_loopback_ws_url(
    raw_url: &str,
    expected_port: Option<u16>,
) -> Result<Url, ExternalChromeError> {
    let trimmed = raw_url.trim();
    let parsed = Url::parse(trimmed)
        .map_err(|_| ExternalChromeError::NonLoopbackEndpoint(trimmed.to_string()))?;
    if parsed.scheme() != "ws" {
        return Err(ExternalChromeError::NonLoopbackEndpoint(format!(
            "expected ws:// scheme, got '{}'",
            parsed.scheme()
        )));
    }
    let port = ensure_strict_loopback_host(&parsed, trimmed)?;
    if let Some(expected) = expected_port {
        if port != expected {
            return Err(ExternalChromeError::NonLoopbackEndpoint(format!(
                "WebSocket port {port} does not match configured loopback port {expected}"
            )));
        }
    }
    if !parsed.path().starts_with("/devtools/") {
        return Err(ExternalChromeError::NonLoopbackEndpoint(format!(
            "unexpected DevTools WebSocket path '{}'",
            parsed.path()
        )));
    }
    Ok(parsed)
}

/// Builds the strictly loopback discovery endpoint `http://127.0.0.1:<port>/json/list`.
pub fn discovery_url(port: u16) -> Result<Url, ExternalChromeError> {
    if port == 0 {
        return Err(ExternalChromeError::InvalidPort(port));
    }
    validate_loopback_http_endpoint(&format!("http://127.0.0.1:{port}/json/list"))
}

/// One attachable external Chrome page target discovered from `/json/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalChromeTarget {
    pub id: String,
    pub title: String,
    pub url: String,
    pub target_type: String,
    pub web_socket_debugger_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favicon_url: Option<String>,
}

#[derive(Deserialize)]
struct RawChromeTarget {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(rename = "type", default)]
    target_type: Option<String>,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    web_socket_debugger_url: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(rename = "faviconUrl", default)]
    favicon_url: Option<String>,
}

/// Parses Chrome's `/json/list` JSON array into attachable loopback `"page"` targets.
///
/// Skips non-page targets (service workers, extensions, DevTools frontends) and entries without
/// a `webSocketDebuggerUrl`. Rejects any page target whose `webSocketDebuggerUrl` is non-loopback
/// or does not match `expected_port`.
pub fn parse_target_list_json(
    raw_json: &str,
    expected_port: Option<u16>,
) -> Result<Vec<ExternalChromeTarget>, ExternalChromeError> {
    let raw_targets: Vec<RawChromeTarget> = serde_json::from_str(raw_json)
        .map_err(|e| ExternalChromeError::InvalidTargetList(e.to_string()))?;
    let mut targets = Vec::new();
    for entry in raw_targets {
        let target_type = entry.target_type.unwrap_or_default();
        if target_type != "page" {
            continue;
        }
        let Some(id) = entry
            .id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let url = entry.url.unwrap_or_default();
        if url.starts_with("devtools://") || url.starts_with("chrome-extension://") {
            continue;
        }
        let Some(ws_raw) = entry
            .web_socket_debugger_url
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let validated_ws = validate_loopback_ws_url(&ws_raw, expected_port)?;
        targets.push(ExternalChromeTarget {
            id,
            title: entry.title.unwrap_or_default(),
            url,
            target_type,
            web_socket_debugger_url: validated_ws.to_string(),
            description: entry.description.filter(|s| !s.is_empty()),
            favicon_url: entry.favicon_url.filter(|s| !s.is_empty()),
        });
    }
    Ok(targets)
}

/// Discovers attachable page targets from a local external Chrome instance listening on
/// `http://127.0.0.1:<config.port>/json/list`.
pub async fn discover_targets(
    config: &ExternalChromeConfig,
) -> Result<Vec<ExternalChromeTarget>, ExternalChromeError> {
    let port = config.validate_enabled()?;
    let url = discovery_url(port)?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HTTP_DISCOVERY_TIMEOUT)
        .build()
        .map_err(|e| ExternalChromeError::Http(e.to_string()))?;

    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| ExternalChromeError::Http(e.to_string()))?;

    let status = response.status();
    if !status.is_success() {
        return Err(ExternalChromeError::Http(format!(
            "Chrome DevTools /json/list returned HTTP {status}"
        )));
    }

    let bytes = response
        .bytes()
        .await
        .map_err(|e| ExternalChromeError::Http(e.to_string()))?;
    if bytes.len() > MAX_DISCOVERY_BODY_BYTES {
        return Err(ExternalChromeError::InvalidTargetList(format!(
            "discovery response exceeded {MAX_DISCOVERY_BODY_BYTES} bytes"
        )));
    }
    let body = String::from_utf8(bytes.to_vec())
        .map_err(|e| ExternalChromeError::InvalidTargetList(e.to_string()))?;
    parse_target_list_json(&body, Some(port))
}

/// Sign-in handoff signal emitted when an external Chrome tab hits an auth wall, reusing
/// [`crate::browser::login_handoff`] classification and [`crate::browser::sign_in_handoff`]
/// identity-provider detection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalChromeAuthWallSignal {
    pub target_id: String,
    pub initial_url: String,
    pub current_url: String,
    pub page_title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registrable_domain: Option<String>,
    pub has_password_field: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    pub handoff_outcome: LoginHandoffOutcome,
    pub sign_in_block: SignInBlock,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_result: Option<LoginHandoffResult>,
    pub reason: String,
}

/// Callback invoked whenever an external Chrome session detects an auth wall.
pub type AuthWallSignalSink = Arc<dyn Fn(&ExternalChromeAuthWallSignal) + Send + Sync>;

/// Classifies an external Chrome tab's current state against [`login_handoff::classify_reload_outcome`]
/// and [`sign_in_handoff::detect_sign_in_block`]. Returns `Some(signal)` when the tab has hit an
/// authentication wall or identity-provider sign-in block requiring user handoff.
#[must_use]
pub fn detect_external_auth_wall(
    target_id: &str,
    initial_url: &str,
    current_url: &str,
    page_title: &str,
    status_code: Option<u16>,
    has_password_field: bool,
) -> Option<ExternalChromeAuthWallSignal> {
    let inspection = ReloadInspection {
        initial_url: initial_url.to_string(),
        final_url: current_url.to_string(),
        status_code,
        has_password_field_after_reload: has_password_field,
    };
    let handoff_outcome = classify_reload_outcome(&inspection);
    let sign_in_block = sign_in_handoff::detect_sign_in_block(current_url, Some(page_title));
    let idp_blocked = matches!(sign_in_block, SignInBlock::Blocked { .. });
    let auth_refused = handoff_outcome == LoginHandoffOutcome::Refused;

    if !auth_refused && !idp_blocked {
        return None;
    }

    let registrable_domain = extract_registrable_domain_from_url(current_url)
        .or_else(|_| extract_registrable_domain_from_url(initial_url))
        .ok();
    let effective_outcome = LoginHandoffOutcome::Refused;
    let handoff_result = registrable_domain.clone().map(|domain| {
        LoginHandoffResult::from_outcome(
            effective_outcome,
            domain,
            "external-chrome".to_string(),
            Some(target_id.to_string()),
            None,
        )
    });

    let reason = if let SignInBlock::Blocked { provider, .. } = &sign_in_block {
        format!("identity provider ({provider:?}) blocked or challenged sign-in")
    } else if matches!(status_code, Some(401 | 403)) {
        format!(
            "HTTP {} authentication required",
            status_code.unwrap_or(401)
        )
    } else if has_password_field {
        "page displays a password sign-in prompt".to_string()
    } else {
        "tab redirected to a sign-in / SSO page".to_string()
    };

    Some(ExternalChromeAuthWallSignal {
        target_id: target_id.to_string(),
        initial_url: initial_url.to_string(),
        current_url: current_url.to_string(),
        page_title: page_title.to_string(),
        registrable_domain,
        has_password_field,
        status_code,
        handoff_outcome: effective_outcome,
        sign_in_block,
        handoff_result,
        reason,
    })
}

/// Interactive element summary returned by [`ExternalChromeSession::snapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalChromeSnapshotElement {
    pub tag: String,
    pub role: String,
    pub text: String,
    pub selector: String,
    pub rect: PickedBoundingRect,
}

/// Snapshot of an attached external Chrome page, including optional auth-wall handoff signal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalChromeSnapshot {
    pub target_id: String,
    pub url: String,
    pub title: String,
    pub text: String,
    pub text_truncated: bool,
    pub elements: Vec<ExternalChromeSnapshotElement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_wall: Option<ExternalChromeAuthWallSignal>,
}

const EXTERNAL_SNAPSHOT_SCRIPT: &str = r#"(() => {
  const MAX_TEXT = 32768;
  const MAX_ELS = 200;
  const rawText = document.body && document.body.innerText ? String(document.body.innerText) : '';
  const textTruncated = rawText.length > MAX_TEXT;
  const text = textTruncated ? rawText.slice(0, MAX_TEXT) : rawText;
  const nodes = document.querySelectorAll('a,button,input,select,textarea,[role="button"],[role="link"],[role="textbox"]');
  const elements = [];
  for (let i = 0; i < nodes.length && elements.length < MAX_ELS; i++) {
    const el = nodes[i];
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) continue;
    const tag = String(el.tagName || '').toLowerCase();
    const role = el.getAttribute('role') || tag;
    const label = (el.getAttribute('aria-label') || el.innerText || el.getAttribute('placeholder') || '').trim().slice(0, 120);
    const idSel = el.id ? '#' + el.id : tag;
    elements.push({
      tag,
      role,
      text: label,
      selector: idSel,
      rect: { x: r.x, y: r.y, width: r.width, height: r.height },
    });
  }
  return JSON.stringify({
    url: String(location.href || ''),
    title: String(document.title || ''),
    text,
    textTruncated,
    elements,
  });
})()"#;

/// Active WebSocket DevTools session attached to one loopback external Chrome page target.
pub struct ExternalChromeSession {
    target_id: String,
    ws_url: Url,
    stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
    auth_wall_sink: Option<AuthWallSignalSink>,
}

impl ExternalChromeSession {
    /// Connects to `target` over a strictly validated `ws://127.0.0.1:<port>/devtools/...` socket.
    pub async fn connect(
        config: &ExternalChromeConfig,
        target: &ExternalChromeTarget,
    ) -> Result<Self, ExternalChromeError> {
        let port = config.validate_enabled()?;
        let ws_url = validate_loopback_ws_url(&target.web_socket_debugger_url, Some(port))?;
        let (stream, _response) = tokio::time::timeout(
            WS_CONNECT_TIMEOUT,
            tokio_tungstenite::connect_async(ws_url.as_str()),
        )
        .await
        .map_err(|_| ExternalChromeError::Timeout("WebSocket connect"))?
        .map_err(|e| ExternalChromeError::WebSocket(e.to_string()))?;

        Ok(Self {
            target_id: target.id.clone(),
            ws_url,
            stream,
            next_id: 1,
            auth_wall_sink: None,
        })
    }

    /// Installs a callback invoked whenever this session detects an auth wall.
    pub fn set_auth_wall_sink(&mut self, sink: AuthWallSignalSink) {
        self.auth_wall_sink = Some(sink);
    }

    #[must_use]
    pub fn target_id(&self) -> &str {
        &self.target_id
    }

    #[must_use]
    pub fn ws_url(&self) -> &Url {
        &self.ws_url
    }

    /// Sends one CDP command and awaits its matching JSON-RPC response.
    pub async fn send_command(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, ExternalChromeError> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let payload = json!({
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();

        tokio::time::timeout(
            CDP_COMMAND_TIMEOUT,
            self.stream.send(WsMessage::Text(payload.into())),
        )
        .await
        .map_err(|_| ExternalChromeError::Timeout("CDP send"))?
        .map_err(|e| ExternalChromeError::WebSocket(e.to_string()))?;

        tokio::time::timeout(CDP_COMMAND_TIMEOUT, async {
            loop {
                let next = self.stream.next().await.ok_or_else(|| {
                    ExternalChromeError::WebSocket("DevTools WebSocket closed".into())
                })?;
                let frame = next.map_err(|e| ExternalChromeError::WebSocket(e.to_string()))?;
                match frame {
                    WsMessage::Text(text) => {
                        let parsed: Value = serde_json::from_str(&text).map_err(|e| {
                            ExternalChromeError::WebSocket(format!("invalid CDP JSON frame: {e}"))
                        })?;
                        if parsed.get("id").and_then(Value::as_u64) != Some(id) {
                            // Unsolicited CDP event notification; keep waiting for our command reply.
                            continue;
                        }
                        if let Some(err) = parsed.get("error") {
                            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32000);
                            let message = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown CDP error")
                                .to_string();
                            return Err(ExternalChromeError::CdpProtocol { code, message });
                        }
                        return Ok(parsed.get("result").cloned().unwrap_or_else(|| json!({})));
                    }
                    WsMessage::Ping(data) => {
                        let _ = self.stream.send(WsMessage::Pong(data)).await;
                    }
                    WsMessage::Pong(_) | WsMessage::Binary(_) | WsMessage::Frame(_) => continue,
                    WsMessage::Close(_) => {
                        return Err(ExternalChromeError::WebSocket(
                            "DevTools WebSocket closed by Chrome".into(),
                        ));
                    }
                }
            }
        })
        .await
        .map_err(|_| ExternalChromeError::Timeout("CDP response"))?
    }

    /// Evaluates JavaScript in the external Chrome tab via [`cdp::evaluate_params`] and
    /// [`cdp::evaluate_result`].
    pub async fn eval(&mut self, script: &str) -> Result<String, ExternalChromeError> {
        let result = self
            .send_command("Runtime.evaluate", cdp::evaluate_params(script))
            .await?;
        Ok(cdp::evaluate_result(&result)?)
    }

    /// Dispatches a trusted left click at `(x, y)` via [`cdp::mouse_click_events`].
    pub async fn click(
        &mut self,
        x: f64,
        y: f64,
        click_count: u32,
    ) -> Result<(), ExternalChromeError> {
        if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
            return Err(ExternalChromeError::Automation(
                "click coordinates must be finite and non-negative".into(),
            ));
        }
        for event in cdp::mouse_click_events(x, y, click_count.clamp(1, 3)) {
            self.send_command("Input.dispatchMouseEvent", event).await?;
        }
        Ok(())
    }

    /// Dispatches a trusted keypress via [`cdp::key_events`].
    pub async fn keypress(&mut self, key: &str) -> Result<(), ExternalChromeError> {
        let parsed = crate::browser_input::parse_keypress(key)?;
        for event in cdp::key_events(&parsed) {
            self.send_command("Input.dispatchKeyEvent", event).await?;
        }
        Ok(())
    }

    /// Captures a full-viewport PNG screenshot via [`cdp::screenshot_params`] and
    /// [`cdp::screenshot_png`].
    pub async fn screenshot_png(&mut self) -> Result<(Vec<u8>, u32, u32), ExternalChromeError> {
        let result = self
            .send_command("Page.captureScreenshot", cdp::screenshot_params())
            .await?;
        Ok(cdp::screenshot_png(&result)?)
    }

    /// Captures a cropped PNG screenshot covering `rect` via [`cdp::clip_screenshot_params`] and
    /// [`cdp::screenshot_png`].
    pub async fn screenshot_clipped_png(
        &mut self,
        rect: &PickedBoundingRect,
    ) -> Result<(Vec<u8>, u32, u32), ExternalChromeError> {
        let params = cdp::clip_screenshot_params(rect)?;
        let result = self.send_command("Page.captureScreenshot", params).await?;
        Ok(cdp::screenshot_png(&result)?)
    }

    /// Picks the DOM element at viewport `(x, y)` and attaches a cropped PNG screenshot.
    pub async fn pick_element_at_point(
        &mut self,
        x: f64,
        y: f64,
    ) -> Result<PickedElementPayload, ExternalChromeError> {
        let script = cdp::element_at_point_script(x, y)?;
        let raw = self.eval(&script).await?;
        let mut payload = cdp::parse_picked_element_payload(&raw)?;
        let (png_bytes, _, _) = self.screenshot_clipped_png(&payload.bounding_rect).await?;
        payload.screenshot_png_base64 =
            Some(base64::engine::general_purpose::STANDARD.encode(png_bytes));
        Ok(payload)
    }

    /// Reads cookies for `urls` via `Network.getCookies`, reusing [`sign_in_handoff::cdp_cookies`].
    pub async fn cookies(
        &mut self,
        urls: &[String],
    ) -> Result<Vec<ImportedCookie>, ExternalChromeError> {
        let params = if urls.is_empty() {
            json!({})
        } else {
            json!({ "urls": urls })
        };
        let result = self.send_command("Network.getCookies", params).await?;
        Ok(sign_in_handoff::cdp_cookies(&result))
    }

    /// Checks whether the external Chrome tab has hit an authentication wall, reusing
    /// [`login_handoff::POST_RELOAD_INSPECT_SCRIPT`] and [`detect_external_auth_wall`].
    pub async fn inspect_auth_wall(
        &mut self,
        initial_url: &str,
        status_code: Option<u16>,
    ) -> Result<Option<ExternalChromeAuthWallSignal>, ExternalChromeError> {
        let raw_inspect = self.eval(POST_RELOAD_INSPECT_SCRIPT).await?;
        let unwrapped = unwrap_eval_json_string(&raw_inspect);
        let parsed: Value = serde_json::from_str(&unwrapped).map_err(|e| {
            ExternalChromeError::Automation(format!("invalid auth-wall inspection payload: {e}"))
        })?;
        let current_url = parsed
            .get("finalUrl")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let has_password_field = parsed
            .get("hasPasswordFieldAfterReload")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let raw_title = self.eval("String(document.title || '')").await?;
        let page_title = unwrap_eval_json_string(&raw_title);
        let signal = detect_external_auth_wall(
            &self.target_id,
            initial_url,
            &current_url,
            &page_title,
            status_code,
            has_password_field,
        );
        if let (Some(sig), Some(sink)) = (signal.as_ref(), self.auth_wall_sink.as_ref()) {
            sink(sig);
        }
        Ok(signal)
    }

    /// Captures a bounded DOM/text snapshot of the external Chrome tab and checks for an auth wall
    /// when `initial_url` is provided (or checks the current URL for IdP sign-in blocks).
    pub async fn snapshot(
        &mut self,
        initial_url: Option<&str>,
    ) -> Result<ExternalChromeSnapshot, ExternalChromeError> {
        let raw = self.eval(EXTERNAL_SNAPSHOT_SCRIPT).await?;
        let unwrapped = unwrap_eval_json_string(&raw);
        let parsed: Value = serde_json::from_str(&unwrapped)
            .map_err(|e| ExternalChromeError::Automation(format!("invalid snapshot JSON: {e}")))?;
        let url = parsed
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let title = parsed
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let raw_text = parsed
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let (text, capped) = cap_utf8(raw_text, MAX_SNAPSHOT_TEXT_BYTES);
        let text_truncated = capped
            || parsed
                .get("textTruncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let elements: Vec<ExternalChromeSnapshotElement> = parsed
            .get("elements")
            .cloned()
            .and_then(|v| serde_json::from_value::<Vec<ExternalChromeSnapshotElement>>(v).ok())
            .unwrap_or_default()
            .into_iter()
            .take(MAX_SNAPSHOT_ELEMENTS)
            .collect();

        let effective_initial = initial_url.unwrap_or(&url);
        let auth_wall = self.inspect_auth_wall(effective_initial, None).await?;

        Ok(ExternalChromeSnapshot {
            target_id: self.target_id.clone(),
            url,
            title,
            text,
            text_truncated,
            elements,
            auth_wall,
        })
    }

    /// Runs Ferryx's unified `observe.js` snapshot over this external Chrome tab when the
    /// `desktop` feature is enabled.
    #[cfg(feature = "desktop")]
    pub async fn observe_snapshot(
        &mut self,
    ) -> Result<super::observe::Observation, ExternalChromeError> {
        let raw = self.eval(&super::observe::observe_script(false)).await?;
        Ok(super::observe::parse_observation(&raw)?)
    }

    /// Closes the DevTools WebSocket connection cleanly.
    pub async fn close(mut self) {
        let _ = self.stream.close(None).await;
    }
}

fn unwrap_eval_json_string(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(inner) = serde_json::from_str::<String>(trimmed) {
        inner
    } else {
        trimmed.to_string()
    }
}

fn cap_utf8(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::Router;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[test]
    fn defaults_are_disabled_on_port_9222_with_canonical_ferryx_keys() {
        assert_eq!(
            EXTERNAL_CHROME_ENABLED_SETTING_KEY,
            "ferryx.browser.externalChromeEnabled"
        );
        assert_eq!(
            EXTERNAL_CHROME_PORT_SETTING_KEY,
            "ferryx.browser.externalChromePort"
        );
        let cfg = ExternalChromeConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.port, 9222);
        assert_eq!(cfg.validate_enabled(), Err(ExternalChromeError::Disabled));
        assert_eq!(
            ExternalChromeConfig::enabled_on_port(0).validate_enabled(),
            Err(ExternalChromeError::InvalidPort(0))
        );
        assert_eq!(
            ExternalChromeConfig::enabled_on_port(9222).validate_enabled(),
            Ok(9222)
        );
    }

    #[test]
    fn loopback_http_validator_accepts_only_127_0_0_1_and_rejects_all_non_loopback() {
        assert!(validate_loopback_http_endpoint("http://127.0.0.1:9222/json/list").is_ok());
        assert_eq!(
            discovery_url(9222).unwrap().as_str(),
            "http://127.0.0.1:9222/json/list"
        );
        assert!(discovery_url(0).is_err());

        let rejected = [
            "http://192.168.1.50:9222/json/list",
            "http://10.0.0.5:9222/json/list",
            "http://0.0.0.0:9222/json/list",
            "http://127.0.0.2:9222/json/list",
            "http://[::1]:9222/json/list",
            "http://localhost:9222/json/list",
            "http://example.com:9222/json/list",
            "http://127.0.0.1.evil.com:9222/json/list",
            "https://127.0.0.1:9222/json/list",
            "http://user:pass@127.0.0.1:9222/json/list",
            "http://127.0.0.1/json/list",
            "file:///etc/passwd",
        ];
        for url in rejected {
            assert!(
                matches!(
                    validate_loopback_http_endpoint(url),
                    Err(ExternalChromeError::NonLoopbackEndpoint(_))
                ),
                "expected NonLoopbackEndpoint for {url}"
            );
        }
    }

    #[test]
    fn loopback_ws_validator_enforces_127_0_0_1_port_and_devtools_path() {
        assert!(
            validate_loopback_ws_url("ws://127.0.0.1:9222/devtools/page/ABC123", Some(9222))
                .is_ok()
        );

        let rejected = [
            ("ws://192.168.0.2:9222/devtools/page/1", Some(9222)),
            ("ws://evil.test:9222/devtools/page/1", Some(9222)),
            ("ws://localhost:9222/devtools/page/1", Some(9222)),
            ("ws://[::1]:9222/devtools/page/1", Some(9222)),
            ("wss://127.0.0.1:9222/devtools/page/1", Some(9222)),
            ("ws://127.0.0.1:9333/devtools/page/1", Some(9222)),
            ("ws://127.0.0.1:9222/not-devtools/page/1", Some(9222)),
            ("ws://user@127.0.0.1:9222/devtools/page/1", Some(9222)),
        ];
        for (url, port) in rejected {
            assert!(
                matches!(
                    validate_loopback_ws_url(url, port),
                    Err(ExternalChromeError::NonLoopbackEndpoint(_))
                ),
                "expected NonLoopbackEndpoint for {url}"
            );
        }
    }

    #[test]
    fn parse_target_list_json_filters_pages_and_rejects_non_loopback_ws_urls() {
        let json = json!([
            {
                "description": "",
                "devtoolsFrontendUrl": "/devtools/inspector.html?ws=127.0.0.1:9222/devtools/page/PAGE1",
                "faviconUrl": "https://example.com/favicon.ico",
                "id": "PAGE1",
                "title": "Dashboard — Example",
                "type": "page",
                "url": "https://app.example.com/dashboard",
                "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/PAGE1"
            },
            {
                "id": "SW1",
                "title": "Service Worker",
                "type": "service_worker",
                "url": "https://app.example.com/sw.js",
                "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/SW1"
            },
            {
                "id": "DEV1",
                "title": "DevTools",
                "type": "page",
                "url": "devtools://devtools/bundled/inspector.html",
                "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/DEV1"
            },
            {
                "id": "NO_WS",
                "title": "Attached Elsewhere",
                "type": "page",
                "url": "https://example.org/"
            }
        ])
        .to_string();

        let targets = parse_target_list_json(&json, Some(9222)).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].id, "PAGE1");
        assert_eq!(targets[0].title, "Dashboard — Example");
        assert_eq!(targets[0].url, "https://app.example.com/dashboard");
        assert_eq!(
            targets[0].web_socket_debugger_url,
            "ws://127.0.0.1:9222/devtools/page/PAGE1"
        );
        assert_eq!(
            targets[0].favicon_url.as_deref(),
            Some("https://example.com/favicon.ico")
        );

        // A page target advertising a non-loopback WebSocket URL must be rejected outright.
        let evil_json = json!([{
            "id": "EVIL",
            "title": "Remote",
            "type": "page",
            "url": "https://app.example.com/",
            "webSocketDebuggerUrl": "ws://10.0.0.99:9222/devtools/page/EVIL"
        }])
        .to_string();
        assert!(matches!(
            parse_target_list_json(&evil_json, Some(9222)),
            Err(ExternalChromeError::NonLoopbackEndpoint(_))
        ));

        // Malformed JSON reports InvalidTargetList.
        assert!(matches!(
            parse_target_list_json("not-json", Some(9222)),
            Err(ExternalChromeError::InvalidTargetList(_))
        ));
    }

    #[test]
    fn detect_external_auth_wall_signals_login_handoff_on_redirect_password_or_idp_block() {
        // 1. Redirect from app page to SSO login triggers login_handoff refusal + offers.
        let redirect_sig = detect_external_auth_wall(
            "PAGE1",
            "https://app.example.com/settings",
            "https://sso.example.com/login?next=%2Fsettings",
            "Sign in",
            Some(200),
            true,
        )
        .expect("redirect to login should emit auth wall signal");
        assert_eq!(redirect_sig.handoff_outcome, LoginHandoffOutcome::Refused);
        assert_eq!(
            redirect_sig.registrable_domain.as_deref(),
            Some("example.com")
        );
        let result = redirect_sig.handoff_result.expect("handoff_result");
        assert!(result.offer_live_view);
        assert!(result.offer_vault_sign_in);

        // 2. HTTP 401 triggers auth wall signal.
        let status_sig = detect_external_auth_wall(
            "PAGE2",
            "https://app.example.com/api",
            "https://app.example.com/api",
            "Unauthorized",
            Some(401),
            false,
        )
        .expect("401 should emit auth wall signal");
        assert!(status_sig.reason.contains("401"));

        // 3. Google disallowed_useragent block triggers SignInBlock::Blocked.
        let idp_sig = detect_external_auth_wall(
            "PAGE3",
            "https://accounts.google.com/v3/signin/rejected?continue=https%3A%2F%2Fmail.google.com%2F",
            "https://accounts.google.com/v3/signin/rejected?continue=https%3A%2F%2Fmail.google.com%2F",
            "Couldn't sign you in",
            Some(200),
            false,
        )
        .expect("Google IdP block should emit auth wall signal");
        assert!(matches!(
            idp_sig.sign_in_block,
            SignInBlock::Blocked {
                provider: sign_in_handoff::SignInProvider::Google,
                ..
            }
        ));

        // 4. Normal authenticated app page emits no auth wall signal.
        assert!(detect_external_auth_wall(
            "PAGE4",
            "https://app.example.com/dashboard",
            "https://app.example.com/dashboard",
            "Dashboard",
            Some(200),
            false,
        )
        .is_none());
    }

    #[tokio::test]
    async fn discover_targets_refuses_when_disabled() {
        let err = discover_targets(&ExternalChromeConfig::default())
            .await
            .unwrap_err();
        assert_eq!(err, ExternalChromeError::Disabled);
    }

    #[tokio::test]
    async fn loopback_discovery_and_cdp_ws_session_roundtrip_eval_click_pick_and_auth_wall() {
        // Minimal 1x1 PNG for Page.captureScreenshot clip response.
        let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let clicks_seen = Arc::new(AtomicUsize::new(0));
        let clicks_clone = Arc::clone(&clicks_seen);

        let app = Router::new()
            .route(
                "/json/list",
                get(move || async move {
                    axum::Json(json!([
                        {
                            "id": "TAB-1",
                            "title": "App Settings",
                            "type": "page",
                            "url": "https://app.example.com/settings",
                            "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/TAB-1")
                        }
                    ]))
                }),
            )
            .route(
                "/devtools/page/TAB-1",
                get(move |ws: WebSocketUpgrade| {
                    let clicks = Arc::clone(&clicks_clone);
                    async move {
                        ws.on_upgrade(move |mut socket: WebSocket| async move {
                            while let Some(Ok(Message::Text(text))) = socket.next().await {
                                let req: Value = serde_json::from_str(&text).unwrap();
                                let id = req["id"].as_u64().unwrap();
                                let method = req["method"].as_str().unwrap();
                                // Send an unsolicited event before the reply to verify framing skips it.
                                let _ = socket
                                    .send(Message::Text(
                                        json!({"method": "Runtime.consoleAPICalled", "params": {}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let result = match method {
                                    "Runtime.evaluate" => {
                                        let expr = req["params"]["expression"].as_str().unwrap_or("");
                                        if expr.contains("elementFromPoint") {
                                            let picked = json!({
                                                "selector": "button#save",
                                                "tagName": "button",
                                                "outerHtml": "<button id=\"save\">Save</button>",
                                                "computedStyles": { "color": "rgb(0, 0, 0)", "display": "inline-flex" },
                                                "boundingRect": { "x": 10.0, "y": 20.0, "width": 80.0, "height": 32.0 },
                                                "pageUrl": "https://app.example.com/settings",
                                                "pageTitle": "App Settings"
                                            })
                                            .to_string();
                                            json!({ "result": { "type": "string", "value": picked } })
                                        } else if expr.contains("hasPasswordFieldAfterReload") {
                                            let inspect = json!({
                                                "finalUrl": "https://login.example.com/signin",
                                                "hasPasswordFieldAfterReload": true
                                            })
                                            .to_string();
                                            json!({ "result": { "type": "string", "value": inspect } })
                                        } else if expr.contains("document.title") && !expr.contains("textTruncated") {
                                            json!({ "result": { "type": "string", "value": "Sign in — Example" } })
                                        } else if expr.contains("textTruncated") {
                                            let snap = json!({
                                                "url": "https://login.example.com/signin",
                                                "title": "Sign in — Example",
                                                "text": "Please sign in",
                                                "textTruncated": false,
                                                "elements": []
                                            })
                                            .to_string();
                                            json!({ "result": { "type": "string", "value": snap } })
                                        } else {
                                            json!({ "result": { "type": "number", "value": 42 } })
                                        }
                                    }
                                    "Input.dispatchMouseEvent" => {
                                        clicks.fetch_add(1, Ordering::SeqCst);
                                        json!({})
                                    }
                                    "Page.captureScreenshot" => {
                                        assert!(req["params"]["clip"]["width"].as_f64().unwrap() > 0.0);
                                        json!({ "data": png_b64 })
                                    }
                                    _ => json!({}),
                                };
                                let reply = json!({ "id": id, "result": result }).to_string();
                                let _ = socket.send(Message::Text(reply.into())).await;
                            }
                        })
                        .into_response()
                    }
                }),
            );

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = ExternalChromeConfig::enabled_on_port(port);
        let targets = discover_targets(&cfg).await.unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].id, "TAB-1");

        let mut session = ExternalChromeSession::connect(&cfg, &targets[0])
            .await
            .unwrap();
        let signalled = Arc::new(AtomicUsize::new(0));
        let signalled_clone = Arc::clone(&signalled);
        session.set_auth_wall_sink(Arc::new(move |sig| {
            assert_eq!(sig.target_id, "TAB-1");
            assert_eq!(sig.handoff_outcome, LoginHandoffOutcome::Refused);
            signalled_clone.fetch_add(1, Ordering::SeqCst);
        }));

        assert_eq!(session.eval("21 * 2").await.unwrap(), "42");
        session.click(15.0, 25.0, 1).await.unwrap();
        assert_eq!(clicks_seen.load(Ordering::SeqCst), 3); // move + press + release

        let picked = session.pick_element_at_point(15.0, 25.0).await.unwrap();
        assert_eq!(picked.selector, "button#save");
        assert_eq!(picked.tag_name, "button");
        assert_eq!(picked.screenshot_png_base64.as_deref(), Some(png_b64));

        let snap = session
            .snapshot(Some("https://app.example.com/settings"))
            .await
            .unwrap();
        assert!(snap.auth_wall.is_some());
        assert_eq!(signalled.load(Ordering::SeqCst), 1);

        session.close().await;
        server.abort();
    }
}
