//! `ferryx browser pipe`: a persistent NDJSON automation channel on stdin/stdout.
//!
//! One request per line, snake_case keys: `{"id":1,"op":"observe","tab_id":"<id>"}`. Each
//! request is answered with one line `{"id":..,"ok":true,"result":..}` or
//! `{"id":..,"ok":false,"error":{"code","message","details"?}}`, strictly in request order.
//! Frames are bounded ([`MAX_FRAME_BYTES`]); a malformed or oversized frame is answered with a
//! typed error and the next frame is still served. Stdout carries frames only; diagnostics go
//! to stderr. EOF on stdin ends the pipe cleanly.
//!
//! The pipe holds no policy of its own: every op becomes the same `BrowserCliRequest` (or
//! controller sub-protocol request) a `ferryx browser <cmd>` call sends, carrying the paired
//! controller credential, and the running app admits it on the one CLI authority path.
//! The MCP adapter (`ferryx::browser::agent::mcp`) shares the framing, translation and transport here.

use serde::Serialize;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use super::catalog::GrantScope;
use super::protocol::BROWSER_CLI_REQUEST_INVALID;
use super::wire::{AgentRequest, AgentResponse};
use crate::browser::model::{
    BrowserAutomationAction, BrowserAutomationRequest, BrowserWaitCondition,
};
use crate::browser_cli::{BrowserCliRequest, BrowserCliResponse, ControllerAuth};

/// Largest accepted frame, matching the app's per-request limit.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Ops the pipe understands, named in its protocol errors.
pub const PIPE_OPS: &str =
    "list, profiles, open, observe, act, batch, navigate, back, forward, reload, close, wait, eval, read, lease, lease_release, upload, native, request_help, get_state, console, cookies, storage, dialog_list, dialog_respond, download_list, focus, tab_activate, screenshot, pdf, network, network_body, viewport_set, viewport_reset, emulate_media, check_layout, grant, request_capability, await, identify, tab_new, cookies_write, storage_write, dialog_policy, download_start, download_cancel, highlight, wait_function, state_export, state_import, extensions, vault_list_for_page, vault_request_use, vault_fill, vault_totp, vault_generate_password, secret_set, secret_list, secret_clear, secret_fill";

/// A frame that could not be read as a request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("frame exceeds the maximum of {max} bytes")]
    TooLarge { max: usize },
    #[error("frame is not valid JSON: {0}")]
    Malformed(String),
}

impl FrameError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::TooLarge { .. } => "PIPE_FRAME_TOO_LARGE",
            Self::Malformed(_) => "PIPE_FRAME_MALFORMED",
        }
    }
}

/// Reads one newline-terminated frame of at most `max` bytes. An oversized line is drained to
/// its end (never buffered) so the next frame starts cleanly. `Ok(None)` is EOF.
async fn read_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> std::io::Result<Option<Result<Vec<u8>, FrameError>>> {
    let mut frame = Vec::new();
    let mut oversized = false;
    let mut seen = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if !seen {
                return Ok(None);
            }
            break;
        }
        seen = true;
        let newline = available.iter().position(|byte| *byte == b'\n');
        let line_end = newline.unwrap_or(available.len());
        if !oversized {
            if frame.len() + line_end > max {
                oversized = true;
                frame = Vec::new();
            } else {
                frame.extend_from_slice(&available[..line_end]);
            }
        }
        reader.consume(newline.map_or(line_end, |index| index + 1));
        if newline.is_some() {
            break;
        }
    }
    if oversized {
        return Ok(Some(Err(FrameError::TooLarge { max })));
    }
    if frame.last() == Some(&b'\r') {
        frame.pop();
    }
    Ok(Some(Ok(frame)))
}

/// The parsed frames of `reader` until EOF; blank lines are skipped. The reader lives in the
/// stream's state, so dropping a pending `next()` (a `select!` branch that lost) loses nothing.
pub fn frames<R>(
    reader: R,
    max: usize,
) -> impl futures_util::Stream<Item = std::io::Result<Result<Value, FrameError>>>
where
    R: AsyncBufRead + Unpin,
{
    futures_util::stream::unfold(reader, move |mut reader| async move {
        loop {
            let parsed = match read_frame(&mut reader, max).await {
                Ok(None) => return None,
                Err(error) => return Some((Err(error), reader)),
                Ok(Some(Ok(bytes))) if bytes.iter().all(u8::is_ascii_whitespace) => continue,
                Ok(Some(Ok(bytes))) => serde_json::from_slice::<Value>(&bytes)
                    .map_err(|error| FrameError::Malformed(error.to_string())),
                Ok(Some(Err(error))) => Err(error),
            };
            return Some((Ok(parsed), reader));
        }
    })
}

/// Writes one response line and flushes it.
pub async fn write_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: &Value,
) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(response).map_err(std::io::Error::other)?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await
}

/// Serves frames from `reader` until EOF. Each frame is answered (when `handle` returns a
/// response) before the next is read, so responses keep request order. Blank lines are skipped.
pub async fn serve<R, W, F, Fut>(
    reader: R,
    mut writer: W,
    max: usize,
    mut handle: F,
) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(Result<Value, FrameError>) -> Fut,
    Fut: std::future::Future<Output = Option<Value>>,
{
    use futures_util::StreamExt as _;
    let mut frames = std::pin::pin!(frames(reader, max));
    while let Some(frame) = frames.next().await {
        if let Some(response) = handle(frame?).await {
            write_response(&mut writer, &response).await?;
        }
    }
    Ok(())
}

/// How the adapters reach the running app. Production uses [`SocketTransport`].
pub trait Transport {
    async fn browser(&self, request: BrowserCliRequest) -> Result<BrowserCliResponse, String>;
    async fn agent(&self, request: AgentRequest) -> Result<AgentResponse, String>;
    /// A fresh `<data>/agent-screenshots/<controller>/<uuid>.png` for a screenshot that names
    /// no path; the app admits that directory without an approval.
    fn screenshot_path(&self) -> Result<String, String>;

    /// Executes a browser request against a specific paired host (`Some(host)`) or the
    /// transport's default target (`None`).
    async fn browser_on_host(
        &self,
        host: Option<&str>,
        request: BrowserCliRequest,
    ) -> Result<BrowserCliResponse, String> {
        match host {
            None | Some("local") | Some("") => self.browser(request).await,
            Some(host) => Err(format!(
                "host routing is not supported by this transport (host: {host})"
            )),
        }
    }

    /// Executes a controller-management request against a specific paired host or default.
    async fn agent_on_host(
        &self,
        host: Option<&str>,
        request: AgentRequest,
    ) -> Result<AgentResponse, String> {
        match host {
            None | Some("local") | Some("") => self.agent(request).await,
            Some(host) => Err(format!(
                "host routing is not supported by this transport (host: {host})"
            )),
        }
    }

    /// Lists non-private browser tabs across this machine and every online paired host
    /// (`browser_list` with `host: "all"`), returning `{ "tabs": [...], "hosts": [...] }`
    /// where each tab carries `machineId`, `tabId`, `owner`, and `state` (`live`/`asleep`).
    async fn list_all_hosts(&self) -> Result<Value, CallError> {
        Err(CallError::new(
            "BROWSER_CLI_UNAVAILABLE",
            "multi-host browser listing is not supported by this transport",
        ))
    }

    /// Default target paired host configured via `--host <id>`, if any.
    fn default_host(&self) -> Option<&str> {
        None
    }
}

/// Sends requests over the browser CLI socket (or through the local daemon to a paired host)
/// as the selected paired controller (`--controller`/`FERRYX_BROWSER_CONTROLLER`, else the
/// default selection).
///
/// While it is in use it holds the controller's presence with the app (one connection for the
/// adapter's lifetime), so the app knows when this process ends.
pub struct SocketTransport {
    controller: Option<String>,
    default_host: Option<String>,
    presence: std::sync::Mutex<Option<(String, tokio::task::JoinHandle<()>)>>,
}

impl SocketTransport {
    pub fn new(controller: Option<String>) -> Self {
        Self::with_host(controller, None)
    }

    pub fn with_host(controller: Option<String>, host: Option<String>) -> Self {
        let default_host = host
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty() && h != "local");
        Self {
            controller,
            default_host,
            presence: std::sync::Mutex::new(None),
        }
    }

    fn effective_host<'a>(&'a self, explicit: Option<&'a str>) -> Option<&'a str> {
        match explicit.map(str::trim) {
            Some("local") => None,
            Some("") | None => self.default_host.as_deref(),
            Some(other) => Some(other),
        }
    }

    /// Read per request, so a pairing or revocation made while the adapter runs takes effect.
    fn auth(&self) -> Result<Option<ControllerAuth>, String> {
        let auth = match super::client::store_dir() {
            Some(dir) => super::client::load_auth(&dir, self.controller.as_deref()),
            None => Ok(None),
        }?;
        if let Some(auth) = &auth {
            self.attend(auth);
        }
        Ok(auth)
    }

    /// Holds presence for `auth`'s controller, replacing one held for another controller. The
    /// holder retries registration until the process ends, so a transport whose holder is gone
    /// is only possible before its first request or after an abort; either way the next
    /// request re-arms it, and one transient failure at startup cannot leave the adapter
    /// unannounced for its whole lifetime (F3 r3b, todo 76).
    fn attend(&self, auth: &ControllerAuth) {
        let mut presence = self
            .presence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if presence
            .as_ref()
            .is_some_and(|(id, held)| *id == auth.id && !held.is_finished())
        {
            return;
        }
        if let Some((_, previous)) = presence.take() {
            previous.abort();
        }
        let task =
            ferryx_foundation::task::spawn(crate::browser_cli::hold_agent_presence(auth.clone()));
        *presence = Some((auth.id.clone(), task));
    }
}

impl Drop for SocketTransport {
    fn drop(&mut self) {
        let presence = self
            .presence
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, held)) = presence.take() {
            held.abort();
        }
    }
}

fn parse_daemon_error_parts(raw: &str) -> (String, String, Option<Value>) {
    if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
        let code = parsed
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("BROWSER_CLI_UNAVAILABLE")
            .to_string();
        let message = parsed
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(raw)
            .to_string();
        let details = parsed.get("details").filter(|v| !v.is_null()).cloned();
        (code, message, details)
    } else {
        ("BROWSER_CLI_UNAVAILABLE".to_string(), raw.to_string(), None)
    }
}

impl Transport for SocketTransport {
    async fn browser(&self, request: BrowserCliRequest) -> Result<BrowserCliResponse, String> {
        self.browser_on_host(None, request).await
    }

    async fn agent(&self, request: AgentRequest) -> Result<AgentResponse, String> {
        self.agent_on_host(None, request).await
    }

    async fn browser_on_host(
        &self,
        host: Option<&str>,
        request: BrowserCliRequest,
    ) -> Result<BrowserCliResponse, String> {
        let auth = self.auth()?;
        let Some(target_host) = self.effective_host(host) else {
            return crate::browser_cli::send_browser_cli_request_as(request, auth)
                .await
                .map_err(|error| error.to_string());
        };
        let req_val = serde_json::to_value(&request).map_err(|error| error.to_string())?;
        match crate::daemon_browser_command::request_browser_agent_forward(
            target_host,
            req_val,
            false,
            auth,
        )
        .await
        {
            Ok(reply) => serde_json::from_value::<BrowserCliResponse>(reply.response)
                .map_err(|error| format!("unreadable remote browser response: {error}")),
            Err(raw) => {
                let (code, message, details) = parse_daemon_error_parts(&raw);
                Ok(BrowserCliResponse::Error {
                    code,
                    message,
                    details,
                })
            }
        }
    }

    async fn agent_on_host(
        &self,
        host: Option<&str>,
        request: AgentRequest,
    ) -> Result<AgentResponse, String> {
        let auth = self.auth()?;
        let Some(target_host) = self.effective_host(host) else {
            return crate::browser_cli::send_agent_request(auth, request).await;
        };
        let req_val = serde_json::to_value(&request).map_err(|error| error.to_string())?;
        match crate::daemon_browser_command::request_browser_agent_forward(
            target_host,
            req_val,
            true,
            auth,
        )
        .await
        {
            Ok(reply) => serde_json::from_value::<AgentResponse>(reply.response)
                .map_err(|error| format!("unreadable remote agent response: {error}")),
            Err(raw) => {
                let (code, message, details) = parse_daemon_error_parts(&raw);
                Ok(AgentResponse::Error {
                    code,
                    message,
                    details,
                })
            }
        }
    }

    async fn list_all_hosts(&self) -> Result<Value, CallError> {
        let auth = self
            .auth()
            .map_err(|message| CallError::new("BROWSER_CLI_UNAVAILABLE", message))?;
        crate::daemon_browser_command::request_browser_list_all(auth)
            .await
            .map_err(|raw| {
                let (code, message, details) = parse_daemon_error_parts(&raw);
                CallError {
                    code,
                    message,
                    details,
                }
            })
    }

    fn default_host(&self) -> Option<&str> {
        self.default_host.as_deref()
    }

    fn screenshot_path(&self) -> Result<String, String> {
        let auth = self.auth()?;
        super::authority::new_agent_screenshot_path(auth.as_ref().map(|auth| auth.id.as_str()))
    }
}

/// One adapter call, already in the app's request vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Browser(BrowserCliRequest),
    Agent(AgentRequest),
    /// One tab's state, read from the listing the controller may see (a missing or hidden
    /// tab is `BROWSER_NOT_FOUND`).
    TabState(String),
    /// A screenshot; without `out_path` it goes to the controller's agent screenshot directory.
    Screenshot {
        browser_id: String,
        out_path: Option<String>,
    },
    /// A screenshot with enhanced options (`full_page`, element `reference`, `annotated`).
    ScreenshotWithOptions {
        browser_id: String,
        out_path: Option<String>,
        full_page: bool,
        reference: Option<String>,
        annotated: bool,
    },
}

/// A refused or failed call: the app's `{code,message,details}` or a local translation error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl CallError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            details: None,
        }
    }
}

fn invalid(message: impl Into<String>) -> CallError {
    CallError::new(BROWSER_CLI_REQUEST_INVALID, message)
}

fn optional_string(args: &Map<String, Value>, key: &str) -> Result<Option<String>, CallError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(invalid(format!("`{key}` must be a string"))),
    }
}

fn required_string(args: &Map<String, Value>, key: &str) -> Result<String, CallError> {
    optional_string(args, key)?.ok_or_else(|| invalid(format!("missing `{key}`")))
}

fn optional_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, CallError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid(format!("`{key}` must be a boolean"))),
    }
}

fn optional_u32(args: &Map<String, Value>, key: &str) -> Result<Option<u32>, CallError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|number| u32::try_from(number).ok())
            .map(Some)
            .ok_or_else(|| invalid(format!("`{key}` must be an unsigned integer"))),
    }
}

/// Exactly one of `tab_id` or `index` (the tab's position in `list` order).
fn tab_or_index(args: &Map<String, Value>) -> Result<(Option<String>, Option<usize>), CallError> {
    let index = match args.get("index") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .ok_or_else(|| invalid("`index` must be an unsigned integer"))?,
        ),
    };
    match (optional_string(args, "tab_id")?, index) {
        (Some(_), Some(_)) | (None, None) => {
            Err(invalid("pass exactly one of `tab_id` or `index`"))
        }
        (tab_id, None) => Ok((tab_id, None)),
        (None, index) => Ok((None, index)),
    }
}

fn tab_id(args: &Map<String, Value>) -> Result<String, CallError> {
    match optional_string(args, "tab_id")? {
        Some(id) => Ok(id),
        None => optional_string(args, "browser_id")?.ok_or_else(|| invalid("missing `tab_id`")),
    }
}

fn wait_condition(value: &Value, key: &str) -> Result<BrowserWaitCondition, CallError> {
    serde_json::from_value(value.clone())
        .map_err(|error| invalid(format!("invalid `{key}`: {error}")))
}

/// `action:{kind, ref?, ...}` in the pipe's snake_case shape to the typed act action.
fn act_action(action: &Map<String, Value>) -> Result<BrowserAutomationAction, CallError> {
    let kind = action
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("`action.kind` must be a string"))?;
    let kind = match kind {
        "scroll_into_view" | "scroll-into-view" => "scrollIntoView",
        other => other,
    };
    let mut shaped: Map<String, Value> = action
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "kind" | "ref"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    shaped.insert("type".into(), Value::from(kind));
    if let Some(reference) = action.get("ref") {
        shaped.insert("reference".into(), reference.clone());
    }
    serde_json::from_value(Value::Object(shaped))
        .map_err(|error| invalid(format!("invalid `action`: {error}")))
}

/// Parses one `browser.batch` step, accepting either pipe snake_case `action:{kind,ref,...}`
/// or raw `BrowserAutomationAction` JSON inside `act` steps.
fn parse_batch_step(value: &Value, index: usize) -> Result<crate::browser_cli::BatchStep, CallError> {
    use crate::browser_cli::BatchStep;
    let obj = value
        .as_object()
        .ok_or_else(|| invalid(format!("batch step {index} must be an object")))?;
    let op = obj
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("batch step {index} missing `op`")))?;
    match op {
        "act" => {
            let generation = match obj.get("generation") {
                None | Some(Value::Null) => 0,
                Some(v) => v.as_u64().ok_or_else(|| {
                    invalid(format!(
                        "batch step {index}: `generation` must be an unsigned integer"
                    ))
                })?,
            };
            let action_obj = obj
                .get("action")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid(format!("batch step {index}: `action` must be an object")))?;
            let action = if action_obj.contains_key("kind") {
                act_action(action_obj)?
            } else {
                serde_json::from_value(Value::Object(action_obj.clone())).map_err(|error| {
                    invalid(format!("batch step {index}: invalid `action`: {error}"))
                })?
            };
            let postcondition = match obj.get("postcondition") {
                None | Some(Value::Null) => None,
                Some(v) => Some(wait_condition(v, "postcondition")?),
            };
            Ok(BatchStep::Act {
                generation,
                action,
                postcondition,
            })
        }
        "wait" => {
            let condition = obj
                .get("condition")
                .ok_or_else(|| invalid(format!("batch step {index}: missing `condition`")))?;
            Ok(BatchStep::Wait {
                condition: wait_condition(condition, "condition")?,
            })
        }
        "observe" => Ok(BatchStep::Observe {
            mode: optional_string(obj, "mode")?,
            max_chars: optional_u32(obj, "max_chars")?,
            diff: optional_bool(obj, "diff")?.unwrap_or(false),
            selector: optional_string(obj, "selector")?,
            reference: match optional_string(obj, "ref")? {
                Some(r) => Some(r),
                None => optional_string(obj, "reference")?,
            },
            show_hidden: optional_bool(obj, "show_hidden")?.unwrap_or(false),
        }),
        "navigate" => Ok(BatchStep::Navigate {
            url: required_string(obj, "url")?,
        }),
        "emulate_media" | "emulateMedia" => Ok(BatchStep::EmulateMedia {
            media: optional_string(obj, "media")?,
            color_scheme: optional_string(obj, "color_scheme")?,
            reduced_motion: optional_string(obj, "reduced_motion")?,
            reset: optional_bool(obj, "reset")?.unwrap_or(false),
        }),
        "check_layout" | "checkLayout" => Ok(BatchStep::CheckLayout),
        "screenshot" => Ok(BatchStep::Screenshot {
            out_path: match optional_string(obj, "path")? {
                Some(p) => Some(p),
                None => optional_string(obj, "out_path")?,
            },
            full_page: optional_bool(obj, "full_page")?.unwrap_or(false),
            reference: match optional_string(obj, "ref")? {
                Some(r) => Some(r),
                None => optional_string(obj, "reference")?,
            },
            annotated: optional_bool(obj, "annotated")?.unwrap_or(false),
        }),
        other => Err(invalid(format!(
            "batch step {index}: unsupported op `{other}` (allowed: act, wait, observe, navigate, emulate_media, check_layout, screenshot)"
        ))),
    }
}

/// Parses a JSON array of `browser.batch` steps (1..=[`crate::browser_cli::MAX_BATCH_STEPS`]),
/// accepting both pipe snake_case `action:{kind,ref,...}` and typed `BrowserAutomationAction` JSON.
pub fn parse_batch_steps(
    raw_steps: &[Value],
) -> Result<Vec<crate::browser_cli::BatchStep>, CallError> {
    if raw_steps.is_empty() {
        return Err(invalid("`steps` cannot be empty"));
    }
    if raw_steps.len() > crate::browser_cli::MAX_BATCH_STEPS {
        return Err(invalid(format!(
            "`steps` exceeds maximum of {} steps",
            crate::browser_cli::MAX_BATCH_STEPS
        )));
    }
    let mut steps = Vec::with_capacity(raw_steps.len());
    for (idx, step) in raw_steps.iter().enumerate() {
        steps.push(parse_batch_step(step, idx)?);
    }
    Ok(steps)
}

/// Maps one op and its arguments to the request the CLI would send. Nothing is sent here, so
/// an op this build does not advertise is refused before any dispatch.
pub fn translate(op: &str, args: &Map<String, Value>) -> Result<Call, CallError> {
    use BrowserCliRequest as R;
    let request = match op {
        "list" => R::List,
        "profiles" => R::ProfilesList,
        "open" => R::Open {
            url: required_string(args, "url")?,
            workspace_id: optional_string(args, "workspace_id")?,
            worktree_path: optional_string(args, "worktree_path")?,
            profile: optional_string(args, "profile")?,
            incognito: optional_bool(args, "incognito")?.unwrap_or(false),
        },
        "observe" => {
            let diff = optional_bool(args, "diff")?.unwrap_or(false);
            let selector = optional_string(args, "selector")?;
            let reference = match optional_string(args, "ref")? {
                Some(r) => Some(r),
                None => optional_string(args, "reference")?,
            };
            let show_hidden = optional_bool(args, "show_hidden")?.unwrap_or(false);
            match optional_string(args, "mode")?.as_deref() {
                None | Some("elements") => R::Snapshot {
                    browser_id: tab_id(args)?,
                    diff,
                    selector,
                    reference,
                    show_hidden,
                },
                Some("text") => R::SnapshotText {
                    browser_id: tab_id(args)?,
                    max_chars: match args.get("max_chars") {
                        None | Some(Value::Null) => None,
                        Some(value) => Some(
                            value
                                .as_u64()
                                .and_then(|chars| u32::try_from(chars).ok())
                                .ok_or_else(|| {
                                    invalid("`max_chars` must be an unsigned integer")
                                })?,
                        ),
                    },
                    diff,
                    selector,
                    reference,
                    show_hidden,
                },
                Some(_) => return Err(invalid("`mode` must be `elements` or `text`")),
            }
        }
        "act" => {
            let generation = args
                .get("generation")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid("`generation` must be an unsigned integer"))?;
            let action = args
                .get("action")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid("`action` must be an object"))?;
            let postcondition = match args.get("postcondition") {
                None | Some(Value::Null) => None,
                Some(value) => Some(wait_condition(value, "postcondition")?),
            };
            if let Some(secret_name) = optional_string(action, "secret")? {
                let kind = action
                    .get("kind")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("`action.kind` must be a string"))?;
                let mode = match kind {
                    "fill" => {
                        if action.contains_key("value") {
                            return Err(invalid("pass either `action.value` or `action.secret`, not both"));
                        }
                        crate::browser_cli::SecretFillMode::Fill
                    }
                    "type" => {
                        if action.contains_key("text") {
                            return Err(invalid("pass either `action.text` or `action.secret`, not both"));
                        }
                        crate::browser_cli::SecretFillMode::Type
                    }
                    _ => {
                        return Err(invalid("`action.secret` is only valid with kind `fill` or `type`"));
                    }
                };
                let reference = match optional_string(action, "ref")? {
                    Some(r) => Some(r),
                    None => optional_string(action, "reference")?,
                };
                if mode == crate::browser_cli::SecretFillMode::Fill && reference.is_none() {
                    return Err(invalid("secret `fill` requires `action.ref`"));
                }
                R::SecretFill {
                    browser_id: tab_id(args)?,
                    generation,
                    reference,
                    secret_name,
                    mode,
                    postcondition,
                }
            } else {
                R::Act {
                    request: BrowserAutomationRequest {
                        browser_id: tab_id(args)?,
                        generation,
                        action: act_action(action)?,
                        postcondition,
                    },
                }
            }
        }
        "batch" => {
            let raw_steps = args
                .get("steps")
                .and_then(Value::as_array)
                .ok_or_else(|| invalid("`steps` must be a JSON array"))?;
            let steps = parse_batch_steps(raw_steps)?;
            R::Batch {
                browser_id: tab_id(args)?,
                steps,
                stop_on_error: optional_bool(args, "stop_on_error")?.unwrap_or(true),
            }
        }
        "navigate" => R::Navigate {
            browser_id: tab_id(args)?,
            url: required_string(args, "url")?,
        },
        "back" => R::Back {
            browser_id: tab_id(args)?,
        },
        "forward" => R::Forward {
            browser_id: tab_id(args)?,
        },
        "reload" => R::Reload {
            browser_id: tab_id(args)?,
        },
        // A tab index (position in browser_list order) selects the tab the way `browser tab close` does.
        "close" => match tab_or_index(args)? {
            (Some(browser_id), None) => R::Close { browser_id },
            (browser_id, index) => R::TabClose { browser_id, index },
        },
        "wait" => {
            let condition = args
                .get("condition")
                .ok_or_else(|| invalid("missing `condition`"))?;
            R::Wait {
                browser_id: tab_id(args)?,
                condition: wait_condition(condition, "condition")?,
            }
        }
        "eval" => R::Eval {
            browser_id: tab_id(args)?,
            script: required_string(args, "script")?,
        },
        "read" => {
            let format = match optional_string(args, "format")?.as_deref() {
                None | Some("text") => crate::browser_cli::BrowserReadFormat::Text,
                Some("markdown") => crate::browser_cli::BrowserReadFormat::Markdown,
                Some("dom") => crate::browser_cli::BrowserReadFormat::Dom,
                Some(_) => return Err(invalid("`format` must be `text`, `markdown` or `dom`")),
            };
            R::Read {
                browser_id: tab_id(args)?,
                format: Some(format),
                max_chars: match args.get("max_chars") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(
                        value
                            .as_u64()
                            .and_then(|chars| u32::try_from(chars).ok())
                            .ok_or_else(|| invalid("`max_chars` must be an unsigned integer"))?,
                    ),
                },
            }
        }
        "lease" => R::TabLease {
            browser_id: tab_id(args)?,
            action: "acquire".into(),
            lease_epoch: None,
        },
        "lease_release" => R::TabLease {
            browser_id: tab_id(args)?,
            action: "release".into(),
            lease_epoch: match args.get("lease_epoch") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .ok_or_else(|| invalid("`lease_epoch` must be an unsigned integer"))?,
                ),
            },
        },
        "grant" => {
            let scopes = match args.get("scopes") {
                None | Some(Value::Null) => Vec::new(),
                Some(value) => serde_json::from_value::<Vec<GrantScope>>(value.clone())
                    .map_err(|error| invalid(format!("invalid `scopes`: {error}")))?,
            };
            return Ok(Call::Agent(AgentRequest::Grant {
                origin: optional_string(args, "origin")?,
                scopes,
                tool: optional_string(args, "tool")?,
                path: optional_string(args, "path")?,
            }));
        }
        "await" => {
            return Ok(Call::Agent(AgentRequest::Await {
                approval_id: required_string(args, "approval_id")?,
            }))
        }
        "upload" => {
            let reference = match optional_string(args, "ref")? {
                Some(r) => r,
                None => {
                    optional_string(args, "reference")?.ok_or_else(|| invalid("missing `ref`"))?
                }
            };
            let generation = match args.get("generation") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .ok_or_else(|| invalid("`generation` must be an unsigned integer"))?,
                ),
            };
            R::Upload {
                browser_id: tab_id(args)?,
                path: required_string(args, "path")?,
                reference,
                generation,
            }
        }
        "native" => {
            let action = args
                .get("action")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid("`action` must be an object"))?;
            let native_action: crate::browser_cli::BrowserNativeInputAction =
                serde_json::from_value(Value::Object(action.clone()))
                    .map_err(|error| invalid(format!("invalid `action`: {error}")))?;
            R::NativeInput {
                browser_id: tab_id(args)?,
                action: native_action,
            }
        }
        "request_help" => R::RequestHelp {
            browser_id: tab_id(args)?,
            reason: optional_string(args, "reason")?,
        },
        "get_state" => return Ok(Call::TabState(tab_id(args)?)),
        "console" => R::Console {
            browser_id: tab_id(args)?,
            errors_only: optional_bool(args, "errors_only")?,
            clear: optional_bool(args, "clear")?,
        },
        "cookies" => R::Cookies {
            browser_id: tab_id(args)?,
            action: "list".into(),
            name: None,
            value: None,
            domain: None,
            path: None,
        },
        "storage" => {
            let kind = optional_string(args, "kind")?.unwrap_or_else(|| "local".into());
            if kind != "local" && kind != "session" {
                return Err(invalid("`kind` must be `local` or `session`"));
            }
            R::Storage {
                browser_id: tab_id(args)?,
                kind,
                action: "get".into(),
                key: optional_string(args, "key")?,
                value: None,
                clear_all: None,
                url: None,
                domain: None,
            }
        }
        "dialog_list" => R::Dialog {
            browser_id: tab_id(args)?,
            action: "list".into(),
            prompt_text: None,
            policy: None,
        },
        "dialog_respond" => {
            let action = required_string(args, "action")?;
            if action != "accept" && action != "dismiss" {
                return Err(invalid("`action` must be `accept` or `dismiss`"));
            }
            R::Dialog {
                browser_id: tab_id(args)?,
                action,
                prompt_text: optional_string(args, "prompt_text")?,
                policy: None,
            }
        }
        "download_list" => R::Download {
            browser_id: None,
            url: None,
            path: None,
            id: None,
            action: "list".into(),
        },
        "focus" => R::Focus {
            browser_id: tab_id(args)?,
        },
        "tab_activate" => {
            let (browser_id, index) = tab_or_index(args)?;
            R::TabSwitch { browser_id, index }
        }
        "screenshot" => {
            let browser_id = tab_id(args)?;
            let out_path = optional_string(args, "path")?;
            let full_page = optional_bool(args, "full_page")?.unwrap_or(false);
            let reference = match optional_string(args, "ref")? {
                Some(r) => Some(r),
                None => optional_string(args, "reference")?,
            };
            let annotated = optional_bool(args, "annotated")?.unwrap_or(false);
            if !full_page && reference.is_none() && !annotated {
                return Ok(Call::Screenshot {
                    browser_id,
                    out_path,
                });
            }
            return Ok(Call::ScreenshotWithOptions {
                browser_id,
                out_path,
                full_page,
                reference,
                annotated,
            });
        }
        "pdf" => R::Pdf {
            browser_id: tab_id(args)?,
            out_path: match optional_string(args, "path")? {
                Some(p) => Some(p),
                None => optional_string(args, "out_path")?,
            },
            format: optional_string(args, "format")?,
            landscape: optional_bool(args, "landscape")?.unwrap_or(false),
            print_background: optional_bool(args, "print_background")?.unwrap_or(true),
        },
        "emulate_media" => R::EmulateMedia {
            browser_id: tab_id(args)?,
            media: optional_string(args, "media")?,
            color_scheme: optional_string(args, "color_scheme")?,
            reduced_motion: optional_string(args, "reduced_motion")?,
            reset: optional_bool(args, "reset")?.unwrap_or(false),
        },
        "check_layout" => R::CheckLayout {
            browser_id: tab_id(args)?,
        },
        "network" => R::NetworkList {
            browser_id: tab_id(args)?,
            limit: optional_u32(args, "limit")?,
            clear: optional_bool(args, "clear")?,
        },
        "network_body" => R::NetworkBody {
            browser_id: tab_id(args)?,
            request_id: required_string(args, "request_id")?,
            max_bytes: optional_u32(args, "max_bytes")?,
        },
        "viewport_set" => R::ViewportSet {
            browser_id: tab_id(args)?,
            width: optional_u32(args, "width")?.ok_or_else(|| invalid("missing `width`"))?,
            height: optional_u32(args, "height")?.ok_or_else(|| invalid("missing `height`"))?,
            device_scale_factor: match args.get("device_scale_factor") {
                None | Some(Value::Null) => None,
                Some(Value::Number(scale)) => Some(scale.clone()),
                Some(_) => return Err(invalid("`device_scale_factor` must be a number")),
            },
            mobile: optional_bool(args, "mobile")?,
            touch: optional_bool(args, "touch")?,
            user_agent: optional_string(args, "user_agent")?,
        },
        "viewport_reset" => R::ViewportReset {
            browser_id: tab_id(args)?,
        },
        "request_capability" => {
            let tool = required_string(args, "tool")?;
            // The catalog name (`browser.screenshot`) or its MCP spelling (`browser_screenshot`).
            let tool = super::catalog::ToolId::ALL
                .iter()
                .map(|tool| tool.as_str())
                .find(|name| *name == tool || name.replace('.', "_") == tool)
                .map_or(tool.clone(), str::to_string);
            return Ok(Call::Agent(AgentRequest::Grant {
                origin: None,
                scopes: Vec::new(),
                tool: Some(tool),
                path: optional_string(args, "path")?,
            }));
        }
        "identify" => R::Identify,
        "tab_new" => R::TabNew {
            url: optional_string(args, "url")?,
            workspace_id: optional_string(args, "workspace_id")?,
            worktree_path: optional_string(args, "worktree_path")?,
            profile: optional_string(args, "profile")?,
            incognito: optional_bool(args, "incognito")?.unwrap_or(false),
        },
        "cookies_write" => {
            let browser_id = tab_id(args)?;
            let name = required_string(args, "name")?;
            match required_string(args, "action")?.as_str() {
                "set" => R::Cookies {
                    browser_id,
                    action: "set".into(),
                    name: Some(name),
                    value: Some(required_string(args, "value")?),
                    domain: optional_string(args, "domain")?,
                    path: optional_string(args, "path")?,
                },
                "clear" | "delete" => R::Cookies {
                    browser_id,
                    action: "clear".into(),
                    name: Some(name),
                    value: None,
                    domain: None,
                    path: None,
                },
                _ => return Err(invalid("`action` must be `set` or `clear`")),
            }
        }
        "storage_write" => {
            let kind = optional_string(args, "kind")?.unwrap_or_else(|| "local".into());
            if kind != "local" && kind != "session" {
                return Err(invalid("`kind` must be `local` or `session`"));
            }
            let browser_id = tab_id(args)?;
            match required_string(args, "action")?.as_str() {
                "set" => R::Storage {
                    browser_id,
                    kind,
                    action: "set".into(),
                    key: Some(required_string(args, "key")?),
                    value: Some(required_string(args, "value")?),
                    clear_all: None,
                    url: None,
                    domain: None,
                },
                "clear" => {
                    let key = optional_string(args, "key")?;
                    let all = optional_bool(args, "all")?.unwrap_or(false);
                    if all == key.is_some() {
                        return Err(invalid("storage clear takes either `key` or `all: true`"));
                    }
                    R::Storage {
                        browser_id,
                        kind,
                        action: "clear".into(),
                        key,
                        value: None,
                        clear_all: all.then_some(true),
                        url: optional_string(args, "url")?,
                        domain: optional_string(args, "domain")?,
                    }
                }
                _ => return Err(invalid("`action` must be `set` or `clear`")),
            }
        }
        "dialog_policy" => {
            let policy = required_string(args, "policy")?;
            if policy != "auto-accept" && policy != "auto-dismiss" {
                return Err(invalid("`policy` must be `auto-accept` or `auto-dismiss`"));
            }
            R::Dialog {
                browser_id: tab_id(args)?,
                action: "policy".into(),
                prompt_text: None,
                policy: Some(policy),
            }
        }
        "download_start" => R::Download {
            browser_id: Some(tab_id(args)?),
            url: Some(required_string(args, "url")?),
            path: Some(required_string(args, "path")?),
            id: None,
            action: "start".into(),
        },
        "download_cancel" => R::Download {
            browser_id: None,
            url: None,
            path: None,
            id: Some(required_string(args, "id")?),
            action: "cancel".into(),
        },
        "highlight" => R::Highlight {
            browser_id: tab_id(args)?,
            selector: required_string(args, "selector")?,
            duration_ms: match args.get("duration_ms") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .ok_or_else(|| invalid("`duration_ms` must be an unsigned integer"))?,
                ),
            },
        },
        "wait_function" => {
            let script = BrowserWaitCondition::Function {
                script: required_string(args, "script")?,
            };
            let condition = match args.get("timeout_ms") {
                None | Some(Value::Null) => script,
                Some(value) => BrowserWaitCondition::WithTimeout {
                    inner: Box::new(script),
                    timeout_ms: value
                        .as_u64()
                        .ok_or_else(|| invalid("`timeout_ms` must be an unsigned integer"))?,
                },
            };
            R::Wait {
                browser_id: tab_id(args)?,
                condition,
            }
        }
        "state_export" => R::StateSave {
            browser_id: tab_id(args)?,
            out_path: required_string(args, "path")?,
        },
        "state_import" => R::StateLoad {
            browser_id: tab_id(args)?,
            in_path: required_string(args, "path")?,
        },
        "extensions" => R::Extensions {
            action: "list".into(),
            extension_id: None,
            profile: optional_string(args, "profile")?,
        },
        "vault_list_for_page" => R::Vault {
            browser_id: tab_id(args)?,
            action: crate::browser_cli::BrowserVaultCliAction::ListForPage,
        },
        "vault_request_use" => R::Vault {
            browser_id: tab_id(args)?,
            action: crate::browser_cli::BrowserVaultCliAction::RequestUse {
                handle: required_string(args, "handle")?,
            },
        },
        "vault_fill" => R::Vault {
            browser_id: tab_id(args)?,
            action: crate::browser_cli::BrowserVaultCliAction::Fill {
                handle: required_string(args, "handle")?,
                grant: required_string(args, "grant")?,
            },
        },
        "vault_totp" => R::Vault {
            browser_id: tab_id(args)?,
            action: crate::browser_cli::BrowserVaultCliAction::Totp {
                handle: required_string(args, "handle")?,
                grant: required_string(args, "grant")?,
            },
        },
        "vault_generate_password" => R::Vault {
            browser_id: tab_id(args)?,
            action: crate::browser_cli::BrowserVaultCliAction::GeneratePassword {
                length: optional_u32(args, "length")?,
                mode: optional_string(args, "mode")?,
                include_lowercase: optional_bool(args, "include_lowercase")?,
                include_uppercase: optional_bool(args, "include_uppercase")?,
                include_digits: optional_bool(args, "include_digits")?,
                include_symbols: optional_bool(args, "include_symbols")?,
                avoid_ambiguous: optional_bool(args, "avoid_ambiguous")?,
                word_count: optional_u32(args, "word_count")?,
                separator: optional_string(args, "separator")?,
                capitalize: optional_bool(args, "capitalize")?,
                include_number: optional_bool(args, "include_number")?,
                store_as: optional_string(args, "store_as")?,
            },
        },
        "secret_set" => R::SecretSet {
            name: required_string(args, "name")?,
            value: crate::browser_cli::RedactedSecret::new(required_string(args, "value")?),
        },
        "secret_list" => R::SecretList,
        "secret_clear" => R::SecretClear {
            name: optional_string(args, "name")?,
        },
        "secret_fill" => {
            let generation = args
                .get("generation")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid("`generation` must be an unsigned integer"))?;
            let mode = match optional_string(args, "mode")?.as_deref() {
                None | Some("fill") => crate::browser_cli::SecretFillMode::Fill,
                Some("type") => crate::browser_cli::SecretFillMode::Type,
                Some(_) => return Err(invalid("`mode` must be `fill` or `type`")),
            };
            let reference = match optional_string(args, "ref")? {
                Some(r) => Some(r),
                None => optional_string(args, "reference")?,
            };
            if mode == crate::browser_cli::SecretFillMode::Fill && reference.is_none() {
                return Err(invalid("`secret_fill` with mode `fill` requires `ref`"));
            }
            let postcondition = match args.get("postcondition") {
                None | Some(Value::Null) => None,
                Some(value) => Some(wait_condition(value, "postcondition")?),
            };
            R::SecretFill {
                browser_id: tab_id(args)?,
                generation,
                reference,
                secret_name: required_string(args, "secret")?,
                mode,
                postcondition,
            }
        }
        other => {
            return Err(CallError::new(
                "PIPE_UNKNOWN_OP",
                format!("unknown op `{other}`; valid ops: {PIPE_OPS}"),
            ))
        }
    };
    Ok(Call::Browser(request))
}

fn serialized<S: Serialize>(value: &S) -> Result<Value, CallError> {
    serde_json::to_value(value)
        .map_err(|error| CallError::new("BROWSER_CLI_RESPONSE_INVALID", error.to_string()))
}

/// Sends a call and maps the app's answer: its error responses become [`CallError`]s.
pub async fn execute<T: Transport>(transport: &T, call: Call) -> Result<Value, CallError> {
    execute_on_host(transport, None, call).await
}

/// Sends a call targeting `host` (`None` uses the transport's default host or local) and maps
/// the answer: error responses become [`CallError`]s.
pub async fn execute_on_host<T: Transport>(
    transport: &T,
    host: Option<&str>,
    call: Call,
) -> Result<Value, CallError> {
    let unavailable = |message: String| CallError::new("BROWSER_CLI_UNAVAILABLE", message);
    let targets_remote = match host.map(str::trim) {
        Some("local") => false,
        Some("") | None => transport.default_host().is_some(),
        Some(_) => true,
    };
    match call {
        Call::Browser(request) => match transport
            .browser_on_host(host, request)
            .await
            .map_err(unavailable)?
        {
            BrowserCliResponse::Error {
                code,
                message,
                details,
            } => Err(CallError {
                code,
                message,
                details,
            }),
            response => serialized(&response),
        },
        Call::Agent(request) => match transport
            .agent_on_host(host, request)
            .await
            .map_err(unavailable)?
        {
            AgentResponse::Error {
                code,
                message,
                details,
            } => Err(CallError {
                code,
                message,
                details,
            }),
            response => serialized(&response),
        },
        Call::TabState(browser_id) => match transport
            .browser_on_host(host, BrowserCliRequest::List)
            .await
            .map_err(unavailable)?
        {
            BrowserCliResponse::List { sessions } => sessions
                .into_iter()
                .find(|session| session.browser_id == browser_id)
                .ok_or_else(|| {
                    CallError::new(
                        "BROWSER_NOT_FOUND",
                        format!("no visible tab `{browser_id}`"),
                    )
                })
                .and_then(|session| serialized(&session)),
            BrowserCliResponse::Error {
                code,
                message,
                details,
            } => Err(CallError {
                code,
                message,
                details,
            }),
            other => Err(CallError::new(
                "BROWSER_CLI_RESPONSE_INVALID",
                format!("unexpected response: {other:?}"),
            )),
        },
        Call::Screenshot {
            browser_id,
            out_path,
        } => {
            let out_path = match out_path {
                Some(path) => path,
                None if targets_remote => String::new(),
                None => transport.screenshot_path().map_err(unavailable)?,
            };
            let request = BrowserCliRequest::Screenshot {
                browser_id,
                out_path,
                full_page: false,
                reference: None,
                annotated: false,
            };
            match transport
                .browser_on_host(host, request)
                .await
                .map_err(unavailable)?
            {
                BrowserCliResponse::Error {
                    code,
                    message,
                    details,
                } => Err(CallError {
                    code,
                    message,
                    details,
                }),
                response => serialized(&response),
            }
        }
        Call::ScreenshotWithOptions {
            browser_id,
            out_path,
            full_page,
            reference,
            annotated,
        } => {
            let out_path = match out_path {
                Some(path) => path,
                None if targets_remote => String::new(),
                None => transport.screenshot_path().map_err(unavailable)?,
            };
            let request = BrowserCliRequest::Screenshot {
                browser_id,
                out_path,
                full_page,
                reference,
                annotated,
            };
            match transport
                .browser_on_host(host, request)
                .await
                .map_err(unavailable)?
            {
                BrowserCliResponse::Error {
                    code,
                    message,
                    details,
                } => Err(CallError {
                    code,
                    message,
                    details,
                }),
                response => serialized(&response),
            }
        }
    }
}

fn success(id: Value, result: Value) -> Value {
    json!({ "id": id, "ok": true, "result": result })
}

fn failure(id: Value, error: &CallError) -> Value {
    json!({ "id": id, "ok": false, "error": error })
}

/// Answers one pipe frame.
pub async fn handle<T: Transport>(transport: &T, frame: Result<Value, FrameError>) -> Value {
    let request = match frame {
        Ok(request) => request,
        Err(error) => {
            return failure(
                Value::Null,
                &CallError::new(error.code(), error.to_string()),
            )
        }
    };
    let Value::Object(request) = request else {
        return failure(Value::Null, &invalid("request must be a JSON object"));
    };
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let Some(op) = request.get("op").and_then(Value::as_str) else {
        return failure(id, &invalid(format!("missing `op`; valid ops: {PIPE_OPS}")));
    };
    let explicit_host = match optional_string(&request, "host") {
        Ok(host) => host,
        Err(error) => return failure(id, &error),
    };
    let effective_host = match explicit_host.as_deref().map(str::trim) {
        Some("local") => None,
        Some("") | None => transport.default_host(),
        Some(other) => Some(other),
    };
    let outcome = if op == "list" && effective_host == Some("all") {
        transport.list_all_hosts().await
    } else {
        match translate(op, &request) {
            Ok(call) => execute_on_host(transport, explicit_host.as_deref(), call).await,
            Err(error) => Err(error),
        }
    };
    match outcome {
        Ok(result) => success(id, result),
        Err(error) => failure(id, &error),
    }
}

/// Runs the pipe over any reader/writer pair until EOF.
pub async fn run<T, R, W>(transport: &T, reader: R, writer: W, max: usize) -> std::io::Result<()>
where
    T: Transport,
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve(reader, writer, max, move |frame| async move {
        Some(handle(transport, frame).await)
    })
    .await
}

/// `ferryx browser pipe`: serves stdin/stdout as the selected controller.
pub async fn run_stdio(controller: Option<String>) -> Result<(), String> {
    run_stdio_with_host(controller, None).await
}

/// `ferryx browser pipe --host <id>`: serves stdin/stdout targeting `host` when given.
pub async fn run_stdio_with_host(
    controller: Option<String>,
    host: Option<String>,
) -> Result<(), String> {
    let transport = SocketTransport::with_host(controller, host);
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    run(&transport, stdin, tokio::io::stdout(), MAX_FRAME_BYTES)
        .await
        .map_err(|error| format!("browser pipe I/O failed: {error}"))
}

#[cfg(any(test, feature = "test-support"))]
pub mod fake_transport {
    use super::*;

    /// Answers like the app would without a grant: list is empty, observe is refused, the
    /// rest succeed. Records what was sent.
    #[derive(Default)]
    pub struct FakeTransport {
        pub seen: std::cell::RefCell<Vec<BrowserCliRequest>>,
        pub agent_seen: std::cell::RefCell<Vec<AgentRequest>>,
        /// Where path-free screenshots go; a screenshot request is answered by writing a PNG
        /// at the requested path when this is set.
        pub screenshot_dir: std::cell::RefCell<Option<std::path::PathBuf>>,
    }

    impl Transport for FakeTransport {
        async fn browser(&self, request: BrowserCliRequest) -> Result<BrowserCliResponse, String> {
            self.seen.borrow_mut().push(request.clone());
            Ok(match request {
                BrowserCliRequest::List => BrowserCliResponse::List {
                    sessions: Vec::new(),
                },
                BrowserCliRequest::Snapshot { .. } => BrowserCliResponse::Error {
                    code: "BROWSER_FORBIDDEN".into(),
                    message: "no grant".into(),
                    details: None,
                },
                BrowserCliRequest::Read {
                    browser_id, format, ..
                } => BrowserCliResponse::ReadContent {
                    browser_id,
                    url: "https://page.test/".into(),
                    title: "Page".into(),
                    format: format.unwrap_or(crate::browser_cli::BrowserReadFormat::Text),
                    content: "# Page\n".into(),
                    truncated: false,
                    byline: None,
                    distilled: true,
                    note: None,
                },
                BrowserCliRequest::Screenshot { out_path, .. }
                    if self.screenshot_dir.borrow().is_some() =>
                {
                    image::RgbaImage::from_pixel(3000, 1000, image::Rgba([10, 20, 30, 255]))
                        .save(&out_path)
                        .expect("write fake screenshot");
                    BrowserCliResponse::ScreenshotSaved { path: out_path }
                }
                // A tab another controller leases answers the typed busy refusal, as the app
                // does when `claim_tab_lease` sees a live foreign lease.
                BrowserCliRequest::TabLease { .. } => BrowserCliResponse::Error {
                    code: "BROWSER_DRIVER_BUSY".into(),
                    message: "the tab lease is held by another controller (epoch 7)".into(),
                    details: Some(json!({"leaseEpoch": 7})),
                },
                _ => BrowserCliResponse::Navigated,
            })
        }

        async fn agent(&self, request: AgentRequest) -> Result<AgentResponse, String> {
            self.agent_seen.borrow_mut().push(request);
            Ok(AgentResponse::Pending {
                approval_id: "a1".into(),
            })
        }

        fn screenshot_path(&self) -> Result<String, String> {
            Ok(self.screenshot_dir.borrow().clone().map_or_else(
                || "/agent-screenshots/local/fresh.png".to_string(),
                |dir| dir.join("fresh.png").to_string_lossy().into_owned(),
            ))
        }
    }
}

#[cfg(all(feature = "test-support", not(test)))]
pub mod tests {
    pub use super::fake_transport::FakeTransport;
}

#[cfg(test)]
pub mod tests {
    pub use super::fake_transport::FakeTransport;
    use super::*;

    async fn run_lines(fake: &FakeTransport, input: &[u8], max: usize) -> Vec<Value> {
        let mut output = Vec::new();
        run(fake, input, &mut output, max)
            .await
            .expect("pipe runs to EOF");
        String::from_utf8(output)
            .expect("utf-8 output")
            .lines()
            .map(|line| serde_json::from_str(line).expect("every output line is one JSON frame"))
            .collect()
    }

    fn error_code(response: &Value) -> &str {
        response["error"]["code"].as_str().unwrap_or_default()
    }

    #[tokio::test]
    async fn eof_ends_the_pipe_cleanly_and_a_last_unterminated_frame_is_answered() {
        let fake = FakeTransport::default();
        assert!(run_lines(&fake, b"", MAX_FRAME_BYTES).await.is_empty());
        let responses = run_lines(&fake, br#"{"id":7,"op":"list"}"#, MAX_FRAME_BYTES).await;
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["id"], 7);
        assert_eq!(responses[0]["ok"], true);
        assert_eq!(responses[0]["result"]["type"], "list");
    }

    #[tokio::test]
    async fn malformed_frame_gets_a_typed_error_and_the_next_frame_is_served() {
        let fake = FakeTransport::default();
        let input = b"{not json\n[1]\n{\"id\":2,\"op\":\"list\"}\n";
        let responses = run_lines(&fake, input, MAX_FRAME_BYTES).await;
        assert_eq!(responses.len(), 3);
        assert_eq!(responses[0]["id"], Value::Null);
        assert_eq!(error_code(&responses[0]), "PIPE_FRAME_MALFORMED");
        assert_eq!(error_code(&responses[1]), BROWSER_CLI_REQUEST_INVALID);
        assert_eq!(responses[2]["id"], 2);
        assert_eq!(responses[2]["ok"], true);
    }

    #[tokio::test]
    async fn oversized_frame_is_refused_without_breaking_the_stream() {
        let fake = FakeTransport::default();
        let mut input = format!(
            "{{\"id\":1,\"op\":\"list\",\"pad\":\"{}\"}}\n",
            "x".repeat(200)
        )
        .into_bytes();
        input.extend_from_slice(b"{\"id\":2,\"op\":\"list\"}\n");
        let responses = run_lines(&fake, &input, 64).await;
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0]["id"], Value::Null);
        assert_eq!(error_code(&responses[0]), "PIPE_FRAME_TOO_LARGE");
        assert_eq!(responses[1]["id"], 2);
        assert_eq!(
            fake.seen.borrow().len(),
            1,
            "the oversized request is never sent"
        );
    }

    #[tokio::test]
    async fn frame_of_exactly_the_limit_is_accepted() {
        let fake = FakeTransport::default();
        let frame = br#"{"id":1,"op":"list"}"#;
        let mut input = frame.to_vec();
        input.push(b'\n');
        let responses = run_lines(&fake, &input, frame.len()).await;
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["ok"], true);
    }

    #[tokio::test]
    async fn responses_keep_request_order_and_blank_lines_are_skipped() {
        let fake = FakeTransport::default();
        let input = concat!(
            "{\"id\":1,\"op\":\"list\"}\n",
            "\n",
            "{\"id\":2,\"op\":\"observe\",\"tab_id\":\"t1\"}\r\n",
            "   \n",
            "{\"id\":3,\"op\":\"navigate\",\"tab_id\":\"t1\",\"url\":\"https://example.test/\"}\n",
            "{\"id\":4,\"op\":\"back\",\"tab_id\":\"t1\"}\n",
        );
        let responses = run_lines(&fake, input.as_bytes(), MAX_FRAME_BYTES).await;
        let ids: Vec<Value> = responses
            .iter()
            .map(|response| response["id"].clone())
            .collect();
        assert_eq!(ids, vec![json!(1), json!(2), json!(3), json!(4)]);
        assert_eq!(error_code(&responses[1]), "BROWSER_FORBIDDEN");
        assert_eq!(
            *fake.seen.borrow(),
            vec![
                BrowserCliRequest::List,
                BrowserCliRequest::Snapshot {
                    browser_id: "t1".into(),
                    diff: false,
                    selector: None,
                    reference: None,
                    show_hidden: false,
                },
                BrowserCliRequest::Navigate {
                    browser_id: "t1".into(),
                    url: "https://example.test/".into()
                },
                BrowserCliRequest::Back {
                    browser_id: "t1".into()
                },
            ]
        );
    }

    fn args(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("object arguments")
    }

    #[test]
    fn read_translates_to_the_cli_read_request() {
        // The pipe's `read` op is the first-class content primitive: it rides the same CLI
        // request admission (`admit_cli`) as every other browser request, never a side door.
        let call = translate(
            "read",
            &args(json!({"tab_id": "t1", "format": "markdown", "max_chars": 2000})),
        )
        .expect("read translates");
        assert_eq!(
            call,
            Call::Browser(BrowserCliRequest::Read {
                browser_id: "t1".into(),
                format: Some(crate::browser_cli::BrowserReadFormat::Markdown),
                max_chars: Some(2000),
            })
        );
        // Defaults: text format, no explicit bound.
        let call = translate("read", &args(json!({"tab_id": "t1"}))).expect("bare read");
        assert_eq!(
            call,
            Call::Browser(BrowserCliRequest::Read {
                browser_id: "t1".into(),
                format: Some(crate::browser_cli::BrowserReadFormat::Text),
                max_chars: None,
            })
        );
        // Malformed input is refused at the boundary: never parsed into a request.
        for bad in [
            json!({"tab_id": "t1", "format": "pdf"}),
            json!({"tab_id": "t1", "max_chars": "big"}),
            json!({"format": "text"}),
        ] {
            assert!(translate("read", &args(bad.clone())).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn read_round_trips_markdown_through_the_pipe() {
        let fake = FakeTransport::default();
        let responses = run_lines(
            &fake,
            br#"{"id":1,"op":"read","tab_id":"t1","format":"markdown"}
"#,
            MAX_FRAME_BYTES,
        )
        .await;
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[0]["ok"], true);
        let result = &responses[0]["result"];
        assert_eq!(result["type"], "readContent");
        assert_eq!(result["browserId"], "t1");
        assert_eq!(result["format"], "markdown");
        assert_eq!(result["content"], "# Page\n");
        assert_eq!(
            *fake.seen.borrow(),
            vec![BrowserCliRequest::Read {
                browser_id: "t1".into(),
                format: Some(crate::browser_cli::BrowserReadFormat::Markdown),
                max_chars: None,
            }]
        );
    }

    #[test]
    fn lease_ops_translate_and_malformed_input_is_refused() {
        assert_eq!(
            translate("lease", &args(json!({"tab_id": "t1"}))).expect("lease"),
            Call::Browser(BrowserCliRequest::TabLease {
                browser_id: "t1".into(),
                action: "acquire".into(),
                lease_epoch: None,
            })
        );
        assert_eq!(
            translate("lease_release", &args(json!({"tab_id": "t1"}))).expect("release"),
            Call::Browser(BrowserCliRequest::TabLease {
                browser_id: "t1".into(),
                action: "release".into(),
                lease_epoch: None,
            })
        );
        assert_eq!(
            translate(
                "lease_release",
                &args(json!({"tab_id": "t1", "lease_epoch": 9}))
            )
            .expect("fenced release"),
            Call::Browser(BrowserCliRequest::TabLease {
                browser_id: "t1".into(),
                action: "release".into(),
                lease_epoch: Some(9),
            })
        );
        // Mandatory tab_id and typed arguments: malformed input never becomes a request.
        for (op, bad) in [
            ("lease", json!({})),
            ("lease", json!({"lease_epoch": 3})),
            ("lease_release", json!({})),
            (
                "lease_release",
                json!({"tab_id": "t1", "lease_epoch": "old"}),
            ),
            ("lease_release", json!({"tab_id": "t1", "lease_epoch": -1})),
        ] {
            assert!(translate(op, &args(bad.clone())).is_err(), "{op} {bad}");
        }
    }

    #[tokio::test]
    async fn lease_error_codes_round_trip_through_the_pipe() {
        let fake = FakeTransport::default();
        let responses = run_lines(
            &fake,
            br#"{"id":1,"op":"lease","tab_id":"t1"}
"#,
            MAX_FRAME_BYTES,
        )
        .await;
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["ok"], false);
        assert_eq!(error_code(&responses[0]), "BROWSER_DRIVER_BUSY");
        assert_eq!(responses[0]["error"]["details"], json!({"leaseEpoch": 7}));
        assert_eq!(
            *fake.seen.borrow(),
            vec![BrowserCliRequest::TabLease {
                browser_id: "t1".into(),
                action: "acquire".into(),
                lease_epoch: None,
            }]
        );
    }

    #[test]
    fn act_translates_to_the_cli_act_request() {
        let call = translate(
            "act",
            &args(json!({
                "tab_id": "t1",
                "generation": 3,
                "action": {"kind": "click", "ref": "d1.2"},
                "postcondition": {"text": "Saved"}
            })),
        )
        .expect("act translates");
        assert_eq!(
            call,
            Call::Browser(BrowserCliRequest::Act {
                request: BrowserAutomationRequest {
                    browser_id: "t1".into(),
                    generation: 3,
                    action: BrowserAutomationAction::Click {
                        reference: "d1.2".into()
                    },
                    postcondition: Some(BrowserWaitCondition::Text {
                        text: "Saved".into()
                    }),
                },
            })
        );
        let fill = translate(
            "act",
            &args(json!({
                "tab_id": "t1",
                "generation": 1,
                "action": {"kind": "fill", "ref": "d1.1", "value": "Ferryx"}
            })),
        )
        .expect("fill translates");
        let Call::Browser(BrowserCliRequest::Act { request }) = fill else {
            panic!("fill is an act");
        };
        assert_eq!(
            request.action,
            BrowserAutomationAction::Fill {
                reference: "d1.1".into(),
                value: "Ferryx".into()
            }
        );
        let missing = translate(
            "act",
            &args(json!({"tab_id": "t1", "action": {"kind": "click", "ref": "d1"}})),
        );
        assert_eq!(
            missing.expect_err("generation is required").code,
            BROWSER_CLI_REQUEST_INVALID
        );
    }

    #[test]
    fn drag_network_and_viewport_ops_translate_to_their_cli_requests() {
        use crate::browser::model::BrowserDragEnd;
        let drag = translate(
            "act",
            &args(json!({
                "tab_id": "t1",
                "generation": 2,
                "action": {"kind": "drag", "from": {"ref": "f1:d.3"}, "to": {"x": 40, "y": 60.5}}
            })),
        )
        .expect("drag translates");
        let Call::Browser(BrowserCliRequest::Act { request }) = drag else {
            panic!("drag is an act")
        };
        assert_eq!(
            request.action,
            BrowserAutomationAction::Drag {
                from: BrowserDragEnd::Element {
                    reference: "f1:d.3".into()
                },
                to: BrowserDragEnd::Point {
                    x: 40.into(),
                    y: serde_json::Number::from_f64(60.5).unwrap()
                },
            }
        );
        assert_eq!(
            translate("network", &args(json!({"tab_id": "t1", "limit": 10}))).expect("network"),
            Call::Browser(BrowserCliRequest::NetworkList {
                browser_id: "t1".into(),
                limit: Some(10),
                clear: None
            })
        );
        assert_eq!(
            translate(
                "network_body",
                &args(json!({"tab_id": "t1", "request_id": "9.4", "max_bytes": 512}))
            )
            .expect("network body"),
            Call::Browser(BrowserCliRequest::NetworkBody {
                browser_id: "t1".into(),
                request_id: "9.4".into(),
                max_bytes: Some(512),
            })
        );
        assert_eq!(
            translate(
                "viewport_set",
                &args(json!({"tab_id": "t1", "width": 390, "height": 844, "mobile": true}))
            )
            .expect("viewport"),
            Call::Browser(BrowserCliRequest::ViewportSet {
                browser_id: "t1".into(),
                width: 390,
                height: 844,
                device_scale_factor: None,
                mobile: Some(true),
                touch: None,
                user_agent: None,
            })
        );
        let missing = translate("viewport_set", &args(json!({"tab_id": "t1", "width": 390})));
        assert_eq!(
            missing.expect_err("height is required").code,
            BROWSER_CLI_REQUEST_INVALID
        );
        assert_eq!(
            translate("viewport_reset", &args(json!({"tab_id": "t1"}))).expect("reset"),
            Call::Browser(BrowserCliRequest::ViewportReset {
                browser_id: "t1".into()
            })
        );
    }

    #[test]
    fn grant_and_await_use_the_controller_sub_protocol() {
        let grant = translate(
            "grant",
            &args(json!({"origin": "http://127.0.0.1:18761", "scopes": ["read", "interact"]})),
        );
        assert_eq!(
            grant.expect("grant translates"),
            Call::Agent(AgentRequest::Grant {
                origin: Some("http://127.0.0.1:18761".into()),
                scopes: vec![GrantScope::Read, GrantScope::Interact],
                tool: None,
                path: None,
            })
        );
        let awaited =
            translate("await", &args(json!({"approval_id": "x"}))).expect("await translates");
        assert_eq!(
            awaited,
            Call::Agent(AgentRequest::Await {
                approval_id: "x".into()
            })
        );
    }

    #[tokio::test]
    async fn upload_native_and_request_help_translate_and_unknown_ops_are_refused() {
        let upload = translate(
            "upload",
            &args(json!({"tab_id": "b1", "path": "/tmp/a.txt", "ref": "d1.3"})),
        )
        .expect("upload translates");
        assert_eq!(
            upload,
            Call::Browser(BrowserCliRequest::Upload {
                browser_id: "b1".into(),
                path: "/tmp/a.txt".into(),
                reference: "d1.3".into(),
                generation: None,
            })
        );

        let native = translate(
            "native",
            &args(json!({"tab_id": "b1", "action": {"kind": "key", "key": "Tab"}})),
        )
        .expect("native translates");
        assert_eq!(
            native,
            Call::Browser(BrowserCliRequest::NativeInput {
                browser_id: "b1".into(),
                action: crate::browser_cli::BrowserNativeInputAction::Key { key: "Tab".into() },
            })
        );

        let help = translate(
            "request_help",
            &args(json!({"tab_id": "b1", "reason": "human sign-in"})),
        )
        .expect("request_help translates");
        assert_eq!(
            help,
            Call::Browser(BrowserCliRequest::RequestHelp {
                browser_id: "b1".into(),
                reason: Some("human sign-in".into()),
            })
        );

        let fake = FakeTransport::default();
        let input = concat!(
            "{\"id\":1,\"op\":\"native\",\"tab_id\":\"b1\",\"action\":\"key\"}\n",
            "{\"id\":2,\"op\":\"teleport\"}\n",
            "{\"id\":3}\n",
        );
        let responses = run_lines(&fake, input.as_bytes(), MAX_FRAME_BYTES).await;
        assert_eq!(responses.len(), 3);
        assert_eq!(error_code(&responses[0]), BROWSER_CLI_REQUEST_INVALID);
        assert_eq!(error_code(&responses[1]), "PIPE_UNKNOWN_OP");
        assert_eq!(responses[2]["id"], 3);
        assert_eq!(error_code(&responses[2]), BROWSER_CLI_REQUEST_INVALID);
        assert!(fake.seen.borrow().is_empty());
        assert!(fake.agent_seen.borrow().is_empty());
    }

    #[test]
    fn inspection_and_focus_ops_translate_to_their_cli_requests() {
        let tab = json!({ "tab_id": "t1" });
        let translated = |op: &str, value: Value| translate(op, &args(value)).expect(op);
        assert_eq!(
            translated("get_state", tab.clone()),
            Call::TabState("t1".into())
        );
        assert_eq!(
            translated(
                "observe",
                json!({ "tab_id": "t1", "mode": "text", "max_chars": 500 })
            ),
            Call::Browser(BrowserCliRequest::SnapshotText {
                browser_id: "t1".into(),
                max_chars: Some(500),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            })
        );
        assert!(translate(
            "observe",
            &args(json!({ "tab_id": "t1", "mode": "pixels" }))
        )
        .is_err());
        assert_eq!(
            translated("console", json!({ "tab_id": "t1", "errors_only": true })),
            Call::Browser(BrowserCliRequest::Console {
                browser_id: "t1".into(),
                errors_only: Some(true),
                clear: None
            })
        );
        let Call::Browser(BrowserCliRequest::Cookies { action, .. }) =
            translated("cookies", tab.clone())
        else {
            panic!("cookies is a cookie request");
        };
        assert_eq!(action, "list");
        let Call::Browser(BrowserCliRequest::Storage {
            kind, action, key, ..
        }) = translated(
            "storage",
            json!({ "tab_id": "t1", "kind": "session", "key": "k" }),
        )
        else {
            panic!("storage is a storage request");
        };
        assert_eq!(
            (kind.as_str(), action.as_str(), key.as_deref()),
            ("session", "get", Some("k"))
        );
        assert!(translate("storage", &args(json!({ "tab_id": "t1", "kind": "disk" }))).is_err());
        let Call::Browser(BrowserCliRequest::Dialog { action, .. }) =
            translated("dialog_list", tab.clone())
        else {
            panic!("dialog_list is a dialog request");
        };
        assert_eq!(action, "list");
        let Call::Browser(BrowserCliRequest::Dialog {
            action,
            prompt_text,
            ..
        }) = translated(
            "dialog_respond",
            json!({ "tab_id": "t1", "action": "accept", "prompt_text": "y" }),
        )
        else {
            panic!("dialog_respond is a dialog request");
        };
        assert_eq!(
            (action.as_str(), prompt_text.as_deref()),
            ("accept", Some("y"))
        );
        assert!(translate(
            "dialog_respond",
            &args(json!({ "tab_id": "t1", "action": "policy" }))
        )
        .is_err());
        let Call::Browser(BrowserCliRequest::Download { action, .. }) =
            translated("download_list", json!({}))
        else {
            panic!("download_list is a download request");
        };
        assert_eq!(action, "list");
        assert_eq!(
            translated("focus", tab.clone()),
            Call::Browser(BrowserCliRequest::Focus {
                browser_id: "t1".into()
            })
        );
        assert_eq!(
            translated("tab_activate", tab.clone()),
            Call::Browser(BrowserCliRequest::TabSwitch {
                browser_id: Some("t1".into()),
                index: None
            })
        );
        assert_eq!(
            translated("screenshot", tab),
            Call::Screenshot {
                browser_id: "t1".into(),
                out_path: None
            }
        );
        assert_eq!(
            translated("request_capability", json!({ "tool": "browser_focus" })),
            Call::Agent(AgentRequest::Grant {
                origin: None,
                scopes: Vec::new(),
                tool: Some("browser.focus".into()),
                path: None
            })
        );
    }

    #[tokio::test]
    async fn get_state_reads_only_a_listed_tab_and_screenshot_defaults_its_path() {
        let fake = FakeTransport::default();
        let missing = execute(&fake, Call::TabState("t1".into()))
            .await
            .expect_err("not listed");
        assert_eq!(missing.code, "BROWSER_NOT_FOUND");
        execute(
            &fake,
            Call::Screenshot {
                browser_id: "t1".into(),
                out_path: None,
            },
        )
        .await
        .expect("sent");
        execute(
            &fake,
            Call::Screenshot {
                browser_id: "t1".into(),
                out_path: Some("/tmp/x.png".into()),
            },
        )
        .await
        .expect("sent");
        assert_eq!(
            fake.seen.borrow()[1..],
            [
                BrowserCliRequest::Screenshot {
                    browser_id: "t1".into(),
                    out_path: "/agent-screenshots/local/fresh.png".into(),
                    full_page: false,
                    reference: None,
                    annotated: false,
                },
                BrowserCliRequest::Screenshot {
                    browser_id: "t1".into(),
                    out_path: "/tmp/x.png".into(),
                    full_page: false,
                    reference: None,
                    annotated: false,
                },
            ]
        );
    }

    #[test]
    fn phase1_pipe_ops_translate_and_reject_invalid_batch_or_secret_args() {
        use crate::browser_cli::{
            BatchStep, BrowserVaultCliAction as VA, RedactedSecret, SecretFillMode,
        };
        let translated = |op: &str, value: Value| translate(op, &args(value)).expect(op);

        assert_eq!(
            translated("profiles", json!({})),
            Call::Browser(BrowserCliRequest::ProfilesList)
        );
        assert_eq!(
            translated(
                "open",
                json!({ "url": "https://a.test/", "profile": "personal", "incognito": true })
            ),
            Call::Browser(BrowserCliRequest::Open {
                url: "https://a.test/".into(),
                workspace_id: None,
                worktree_path: None,
                profile: Some("personal".into()),
                incognito: true,
            })
        );
        assert_eq!(
            translated(
                "observe",
                json!({ "tab_id": "t1", "mode": "text", "max_chars": 500, "diff": true, "selector": "#app", "ref": "e1", "show_hidden": true })
            ),
            Call::Browser(BrowserCliRequest::SnapshotText {
                browser_id: "t1".into(),
                max_chars: Some(500),
                diff: true,
                selector: Some("#app".into()),
                reference: Some("e1".into()),
                show_hidden: true,
            })
        );
        assert_eq!(
            translated(
                "screenshot",
                json!({ "tab_id": "t1", "full_page": true, "annotated": true })
            ),
            Call::ScreenshotWithOptions {
                browser_id: "t1".into(),
                out_path: None,
                full_page: true,
                reference: None,
                annotated: true,
            }
        );
        assert_eq!(
            translated("pdf", json!({ "tab_id": "t1", "format": "Letter", "landscape": true })),
            Call::Browser(BrowserCliRequest::Pdf {
                browser_id: "t1".into(),
                out_path: None,
                format: Some("Letter".into()),
                landscape: true,
                print_background: true,
            })
        );
        assert_eq!(
            translated(
                "emulate_media",
                json!({ "tab_id": "t1", "color_scheme": "dark", "reduced_motion": "reduce" })
            ),
            Call::Browser(BrowserCliRequest::EmulateMedia {
                browser_id: "t1".into(),
                media: None,
                color_scheme: Some("dark".into()),
                reduced_motion: Some("reduce".into()),
                reset: false,
            })
        );
        assert_eq!(
            translated("check_layout", json!({ "tab_id": "t1" })),
            Call::Browser(BrowserCliRequest::CheckLayout {
                browser_id: "t1".into(),
            })
        );
        assert_eq!(
            translated(
                "batch",
                json!({ "tab_id": "t1", "steps": [{ "op": "navigate", "url": "https://a.test/" }, { "op": "check_layout" }] })
            ),
            Call::Browser(BrowserCliRequest::Batch {
                browser_id: "t1".into(),
                steps: vec![
                    BatchStep::Navigate {
                        url: "https://a.test/".into(),
                    },
                    BatchStep::CheckLayout,
                ],
                stop_on_error: true,
            })
        );
        assert!(translate("batch", &args(json!({ "tab_id": "t1", "steps": [] }))).is_err());
        assert!(translate(
            "batch",
            &args(json!({ "tab_id": "t1", "steps": [{ "op": "sleep_ms", "ms": 100 }] }))
        )
        .is_err());
        let too_many: Vec<Value> = (0..=crate::browser_cli::MAX_BATCH_STEPS)
            .map(|_| json!({ "op": "check_layout" }))
            .collect();
        assert!(translate("batch", &args(json!({ "tab_id": "t1", "steps": too_many }))).is_err());

        assert_eq!(
            translated(
                "act",
                json!({ "tab_id": "t1", "generation": 4, "action": { "kind": "type", "secret": "otp" } })
            ),
            Call::Browser(BrowserCliRequest::SecretFill {
                browser_id: "t1".into(),
                generation: 4,
                reference: None,
                secret_name: "otp".into(),
                mode: SecretFillMode::Type,
                postcondition: None,
            })
        );
        assert!(translate(
            "act",
            &args(json!({ "tab_id": "t1", "generation": 4, "action": { "kind": "fill", "ref": "e1", "value": "x", "secret": "y" } }))
        )
        .is_err());
        assert!(translate(
            "act",
            &args(json!({ "tab_id": "t1", "generation": 4, "action": { "kind": "click", "ref": "e1", "secret": "y" } }))
        )
        .is_err());

        assert_eq!(
            translated("secret_set", json!({ "name": "k", "value": "v" })),
            Call::Browser(BrowserCliRequest::SecretSet {
                name: "k".into(),
                value: RedactedSecret::new("v".into()),
            })
        );
        assert_eq!(
            translated("secret_list", json!({})),
            Call::Browser(BrowserCliRequest::SecretList)
        );
        assert_eq!(
            translated("secret_clear", json!({ "name": "k" })),
            Call::Browser(BrowserCliRequest::SecretClear {
                name: Some("k".into()),
            })
        );
        assert_eq!(
            translated("vault_list_for_page", json!({ "tab_id": "t1" })),
            Call::Browser(BrowserCliRequest::Vault {
                browser_id: "t1".into(),
                action: VA::ListForPage,
            })
        );
    }
}
