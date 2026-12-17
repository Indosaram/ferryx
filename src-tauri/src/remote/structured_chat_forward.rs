//! Structured Chat for a pane whose session runs on a paired host.
//!
//! A `daemon-session:` pane is a proxy: its agent, its working directory and its files are on
//! the owning host. A Structured Chat opened beside such a pane must run there too, so this
//! daemon never starts a provider for it. It forwards each op to the owner's own
//! `/api/v1/structured-chat` route over the paired channel, and the owner answers exactly as it
//! answers its own clients.
//!
//! Two routes reach an owner. `openForPane` names the pane: the owner is the descriptor's host
//! and the pane is named by the session id and daemon incarnation this daemon recorded when it
//! attached, never by a path, so the owner resolves the directory from its own live session.
//! Every later op names the host the open answered with, and that host must still be a
//! machine-scoped row of this computer's paired inventory.
//!
//! A read may be replayed on a fresh channel. The `events` long-poll is not: a replay would park
//! a second poll behind the first, so it is sent once with a budget just past the owner's own
//! poll timeout. A mutation is sent once; a transport failure after dispatch is
//! `OPERATION_OUTCOME_UNKNOWN`, because the owner may have applied it.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::daemon::protocol::{DaemonResponse, StructuredChatRoute};
use crate::ipc::structured_chat::StructuredChatRequest;
use crate::paired_host::client::{ClientError, RequestOptions, VAULT_SYNC_REQUEST_TIMEOUT};
use crate::paired_host::inventory::{GrantScope, HostView};
use crate::paired_host::secure_http::HttpResponse;
use crate::paired_host::service::PairedHostService;
use crate::remote::reference_chat::paired_forward::{transport_error, PairedChatRoute};
use crate::scoped_contracts::{Epoch, ScopeErrorCode};
use crate::terminal::paired_daemon::Descriptor;

/// What an owner advertises when its gateway serves `open-for-pane` to a paired machine peer.
pub(crate) const STRUCTURED_CHAT_CAPABILITY: &str = "structuredChatV1";

/// The forward budget for one `events` long-poll: the owner holds it up to its own poll timeout,
/// and an empty page after that is the expected answer, not a dead channel.
pub(crate) const EVENTS_FORWARD_TIMEOUT: Duration =
    Duration::from_secs(crate::structured_chat::store::EVENTS_LONG_POLL_TIMEOUT.as_secs() + 10);

/// The largest owner reply read back. A `media` blob is the biggest answer the surface sends;
/// the relay carries one HTTP message of at most 8 MiB, so a larger one could never arrive.
const REPLY_MAX_BYTES: usize = 8 * 1024 * 1024;

const CAPABILITIES_MAX_BYTES: usize = crate::remote::machine_protocol::MACHINE_JSON_MAX_BYTES;

const CAPABILITIES_PATH: &str = "/api/v1/capabilities";

const SESSIONS_PATH: &str = "/api/v1/structured-chat/sessions";

/// The owner route a paired pane's chat opens through.
pub(crate) const OPEN_FOR_PANE_PATH: &str = "/api/v1/structured-chat/sessions/open-for-pane";

/// The op this lane adds on the pane route; it has no counterpart on the local command.
pub(crate) const OPEN_FOR_PANE_OP: &str = "openForPane";

/// Every op the local `cmd_structured_chat` serves, with the owner method and the route below
/// `/sessions` it maps to (`{…}` segments are filled from the request).
const OPS: [(&str, &str, &str); 28] = [
    ("createSession", "POST", ""),
    ("listSessions", "GET", ""),
    ("turn", "POST", "/{sessionId}/turns"),
    ("history", "GET", "/{sessionId}/history"),
    ("events", "GET", "/{sessionId}/events"),
    ("steer", "POST", "/{sessionId}/steer"),
    ("interrupt", "POST", "/{sessionId}/interrupt"),
    ("rollback", "POST", "/{sessionId}/rollback"),
    ("approve", "POST", "/{sessionId}/approvals/{requestId}"),
    ("settings", "PUT", "/{sessionId}/settings"),
    ("capabilities", "GET", "/{sessionId}/capabilities"),
    ("clear", "POST", "/{sessionId}/clear"),
    ("compact", "POST", "/{sessionId}/compact"),
    ("resume", "POST", "/{sessionId}/resume"),
    ("commands", "GET", "/{sessionId}/commands"),
    (
        "answerExtensionUi",
        "POST",
        "/{sessionId}/extension-ui/{requestId}",
    ),
    ("tree", "GET", "/{sessionId}/tree"),
    ("navigateTree", "POST", "/{sessionId}/navigate-tree"),
    ("fork", "POST", "/{sessionId}/fork"),
    ("clone", "POST", "/{sessionId}/clone"),
    ("editMessage", "POST", "/{sessionId}/edit-message"),
    ("rename", "PUT", "/{sessionId}/name"),
    ("stats", "GET", "/{sessionId}/stats"),
    ("reload", "POST", "/{sessionId}/reload"),
    (
        "media",
        "GET",
        "/{sessionId}/media/{toolCallId}/{contentIndex}",
    ),
    ("clearQueue", "POST", "/{sessionId}/queue/clear"),
    ("modelPreferences", "PUT", "/{sessionId}/models/preferences"),
    ("closeSession", "DELETE", "/{sessionId}"),
];

/// The body of `POST /api/v1/structured-chat/sessions/open-for-pane`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct OpenForPaneBody {
    pub provider: String,
    /// The owner's own session id for the pane: what the paired attach recorded.
    pub pane_session_id: String,
    /// The owner daemon incarnation the attach saw; any other is `TARGET_EXPIRED`.
    pub daemon_epoch: Epoch,
}

/// The owner's answer to an open: the session and the pane directory's relative label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OpenedForPane {
    pub session_id: String,
    pub cwd_label: String,
}

/// The only body the desktop may send with `openForPane`. A `cwd` or any other field is refused:
/// the directory is the owner's to resolve.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OpenForPaneRequest {
    provider: String,
}

/// One owner request, as it goes on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnerRequest {
    pub method: &'static str,
    pub path: String,
    pub body: Option<Vec<u8>>,
    pub options: RequestOptions,
}

impl OwnerRequest {
    fn mutates(&self) -> bool {
        self.method != "GET"
    }
}

/// A refusal this daemon answers itself, in the owner's own `{error}` envelope.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Refusal {
    pub status: u16,
    pub body: Value,
}

/// The paired channel to an owner. The daemon's [`PairedHostService`] in production; a scripted
/// owner in tests, so the forwarding rules are checked without a network.
#[async_trait::async_trait]
pub(crate) trait OwnerLink: Send + Sync {
    async fn hosts(&self) -> Result<Vec<HostView>, ClientError>;

    async fn send(
        &self,
        host_id: &str,
        request: &OwnerRequest,
        limit: usize,
    ) -> Result<HttpResponse, ClientError>;
}

#[async_trait::async_trait]
impl OwnerLink for PairedHostService {
    async fn hosts(&self) -> Result<Vec<HostView>, ClientError> {
        self.list().await.map_err(ClientError::from)
    }

    async fn send(
        &self,
        host_id: &str,
        request: &OwnerRequest,
        limit: usize,
    ) -> Result<HttpResponse, ClientError> {
        crate::paired_host::client::host_secure_request_with(
            self,
            host_id,
            request.method,
            &request.path,
            request.body.as_deref(),
            limit,
            request.options,
        )
        .await
    }
}

/// Forwards one Structured Chat op to the host that owns it and answers with the owner's reply
/// (or this daemon's own refusal) in the owner's envelope.
pub(crate) async fn forward(
    link: &dyn OwnerLink,
    descriptor: Option<Descriptor>,
    route: &StructuredChatRoute,
    request: &StructuredChatRequest,
) -> DaemonResponse {
    let (host_id, outcome) = match route {
        StructuredChatRoute::Pane { backend_session_id } => {
            let Some(pane) = descriptor.as_ref().and_then(|descriptor| {
                PairedChatRoute::for_session(descriptor, backend_session_id)
            }) else {
                return reply(
                    String::new(),
                    Err(refusal(
                        ScopeErrorCode::Unsupported,
                        "this pane does not run on a paired host; its structured chat opens on this computer",
                        Default::default(),
                    )),
                );
            };
            let outcome = open_for_pane(link, &pane, request).await;
            (pane.host_id, outcome)
        }
        StructuredChatRoute::Host { host_id } => {
            let outcome = forward_op(link, host_id, request).await;
            (host_id.clone(), outcome)
        }
    };
    reply(host_id, outcome)
}

fn reply(host_id: String, outcome: Result<(u16, Value), Refusal>) -> DaemonResponse {
    let (status, body) = match outcome {
        Ok(answer) => answer,
        Err(refused) => (refused.status, refused.body),
    };
    DaemonResponse::StructuredChatForwardOk {
        host_id,
        status,
        body,
    }
}

async fn open_for_pane(
    link: &dyn OwnerLink,
    pane: &PairedChatRoute,
    request: &StructuredChatRequest,
) -> Result<(u16, Value), Refusal> {
    if request.op != OPEN_FOR_PANE_OP {
        return Err(invalid(format!(
            "a pane route opens the chat only; `{}` goes to the host the open answered with",
            request.op
        )));
    }
    let open: OpenForPaneRequest = request
        .body
        .clone()
        .ok_or_else(|| invalid("openForPane needs a provider".into()))
        .and_then(|body| {
            serde_json::from_value(body)
                .map_err(|error| invalid(format!("the open body is not readable: {error}")))
        })?;
    if open.provider.trim().is_empty() {
        return Err(invalid("openForPane needs a provider".into()));
    }
    let host = admitted_host(link, &pane.host_id).await?;
    let details = host_details(&host, None);
    let capabilities = OwnerRequest {
        method: "GET",
        path: CAPABILITIES_PATH.into(),
        body: None,
        options: read_options(),
    };
    let response = link
        .send(&host.host_id, &capabilities, CAPABILITIES_MAX_BYTES)
        .await
        .map_err(|error| transport_refusal(&error, true, &host))?;
    if !owner_serves_structured_chat(response.status, &response.body) {
        return Err(refusal(
            ScopeErrorCode::Unsupported,
            "the pane's owning host runs a Ferryx that cannot open structured chat for a paired pane; update it",
            host_details(&host, Some("ownerTooOld")),
        ));
    }
    let body = OpenForPaneBody {
        provider: open.provider,
        pane_session_id: pane.session_id.clone(),
        daemon_epoch: pane.daemon_epoch,
    };
    let open = OwnerRequest {
        method: "POST",
        path: OPEN_FOR_PANE_PATH.into(),
        body: Some(serde_json::to_vec(&body).expect("the open body serializes")),
        options: mutation_options(),
    };
    let response = link
        .send(&host.host_id, &open, REPLY_MAX_BYTES)
        .await
        .map_err(|error| transport_refusal(&error, false, &host))?;
    // The owner's NOT_FOUND is an unknown or ended pane: it keeps its code and says so.
    let ended = response.status == 404;
    let (status, body) = owner_answer(response, &host_details(&host, ended.then_some("expired")));
    if !(200..300).contains(&status) {
        return Ok((status, body));
    }
    // A 2xx that names no session may still have started one; nothing here can find it again.
    let opened: OpenedForPane = serde_json::from_value(body).map_err(|_| {
        refusal(
            ScopeErrorCode::OperationOutcomeUnknown,
            "the owning host answered the open without a session; it was not sent again",
            details.clone(),
        )
    })?;
    if opened.session_id.is_empty() {
        return Err(refusal(
            ScopeErrorCode::OperationOutcomeUnknown,
            "the owning host answered the open without a session; it was not sent again",
            details,
        ));
    }
    Ok((
        status,
        serde_json::json!({
            "hostId": host.host_id,
            "hostLabel": host.display_label,
            "sessionId": opened.session_id,
            "cwdLabel": opened.cwd_label,
        }),
    ))
}

async fn forward_op(
    link: &dyn OwnerLink,
    host_id: &str,
    request: &StructuredChatRequest,
) -> Result<(u16, Value), Refusal> {
    let owner_request = owner_request(request)?;
    let host = admitted_host(link, host_id).await?;
    let details = host_details(&host, None);
    let response = link
        .send(&host.host_id, &owner_request, REPLY_MAX_BYTES)
        .await
        .map_err(|error| transport_refusal(&error, !owner_request.mutates(), &host))?;
    Ok(owner_answer(response, &details))
}

/// The owner request one op becomes: the route the owner's router mounts for it, ids in their
/// own path segments, the read cursor in the query and any body as JSON.
pub(crate) fn owner_request(request: &StructuredChatRequest) -> Result<OwnerRequest, Refusal> {
    let (_, method, template) = OPS
        .iter()
        .copied()
        .find(|(op, _, _)| *op == request.op)
        .ok_or_else(|| invalid(format!("unknown structured-chat op {}", request.op)))?;
    let empty = serde_json::Map::new();
    let fields = match &request.body {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(fields)) => fields,
        Some(_) => return Err(invalid("a structured-chat body must be an object".into())),
    };
    let mut path = format!("{SESSIONS_PATH}{template}");
    if path.contains("{sessionId}") {
        let session = request.session_id.as_deref().unwrap_or_default();
        path = path.replace("{sessionId}", &segment(session, "sessionId")?);
    }
    for name in ["requestId", "toolCallId"] {
        let placeholder = format!("{{{name}}}");
        if path.contains(&placeholder) {
            let value = fields.get(name).and_then(Value::as_str).unwrap_or_default();
            path = path.replace(&placeholder, &segment(value, name)?);
        }
    }
    if path.contains("{contentIndex}") {
        let index = optional_u64(fields, "contentIndex")?.unwrap_or(0);
        path = path.replace("{contentIndex}", &index.to_string());
    }
    let keys: &[&str] = match request.op.as_str() {
        "history" => &["after", "before", "limit"],
        "events" => &["after"],
        _ => &[],
    };
    if !keys.is_empty() {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.append_pair(
            "after",
            &optional_u64(fields, "after")?.unwrap_or(0).to_string(),
        );
        for key in &keys[1..] {
            if let Some(value) = optional_u64(fields, key)? {
                query.append_pair(key, &value.to_string());
            }
        }
        path = format!("{path}?{}", query.finish());
    }
    let body = match method {
        "GET" | "DELETE" => None,
        _ => {
            let bytes = serde_json::to_vec(fields).expect("a JSON object serializes");
            if bytes.len() > crate::remote::server::STRUCTURED_CHAT_BODY_MAX {
                return Err(refusal(
                    ScopeErrorCode::PayloadTooLarge,
                    "the request is larger than the owning host reads",
                    Default::default(),
                ));
            }
            Some(bytes)
        }
    };
    let options = match (method, request.op.as_str()) {
        ("GET", "events") => RequestOptions {
            retry: false,
            timeout: EVENTS_FORWARD_TIMEOUT,
        },
        ("GET", _) => read_options(),
        _ => mutation_options(),
    };
    Ok(OwnerRequest {
        method,
        path,
        body,
        options,
    })
}

fn read_options() -> RequestOptions {
    RequestOptions {
        retry: true,
        timeout: VAULT_SYNC_REQUEST_TIMEOUT,
    }
}

fn mutation_options() -> RequestOptions {
    RequestOptions {
        retry: false,
        timeout: VAULT_SYNC_REQUEST_TIMEOUT,
    }
}

/// One id as one path segment: never empty, never a dot segment, `/` encoded.
fn segment(value: &str, name: &str) -> Result<String, Refusal> {
    if value.is_empty() || value == "." || value == ".." {
        return Err(invalid(format!("`{name}` is missing or not an id")));
    }
    Ok(url::form_urlencoded::byte_serialize(value.as_bytes()).collect())
}

fn optional_u64(
    fields: &serde_json::Map<String, Value>,
    name: &str,
) -> Result<Option<u64>, Refusal> {
    match fields.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| invalid(format!("`{name}` must be a non-negative integer"))),
    }
}

/// The paired host a forwarded op may reach: a machine-scoped row of this computer's inventory.
async fn admitted_host(link: &dyn OwnerLink, host_id: &str) -> Result<HostView, Refusal> {
    let hosts = link.hosts().await.map_err(|error| {
        refusal(
            ScopeErrorCode::InventoryIncomplete,
            &format!(
                "this computer's paired hosts could not be read ({})",
                error.code
            ),
            Default::default(),
        )
    })?;
    let Some(host) = hosts.into_iter().find(|host| host.host_id == host_id) else {
        let mut details = serde_json::Map::new();
        details.insert("hostId".into(), Value::from(host_id));
        details.insert("cause".into(), Value::from("hostNotPaired"));
        return Err(refusal(
            ScopeErrorCode::NotFound,
            "that host is not paired with this computer",
            details,
        ));
    };
    if host.grant_scope != GrantScope::Machine {
        return Err(refusal(
            ScopeErrorCode::Unsupported,
            "that host is paired for viewing only; pair it again with machine access to chat on it",
            host_details(&host, Some("repairRequired")),
        ));
    }
    Ok(host)
}

/// Does the owner's capability document name this lane's capability?
fn owner_serves_structured_chat(status: u16, body: &[u8]) -> bool {
    (200..300).contains(&status)
        && serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|document| document.get("capabilities").cloned())
            .and_then(|names| names.as_array().cloned())
            .is_some_and(|names| {
                names
                    .iter()
                    .any(|name| name.as_str() == Some(STRUCTURED_CHAT_CAPABILITY))
            })
}

/// The owner's reply as JSON, with the host named in a refusal's `details`.
fn owner_answer(response: HttpResponse, details: &serde_json::Map<String, Value>) -> (u16, Value) {
    let status = response.status;
    let mut body = match response.body.is_empty() {
        true => Value::Null,
        false => serde_json::from_slice(&response.body).unwrap_or_else(|_| {
            Value::String(String::from_utf8_lossy(&response.body).into_owned())
        }),
    };
    if !(200..300).contains(&status) {
        // An owner (or a proxy in front of it) that refused without the `{error}` envelope still
        // reaches the desktop as an error naming the host, never as a bare body.
        if body.get("error").and_then(Value::as_object).is_none() {
            let message = match &body {
                Value::String(text) if !text.trim().is_empty() => text.clone(),
                _ => format!("the owning host answered HTTP {status}"),
            };
            body = serde_json::json!({ "error": {
                "code": owner_status_code(status),
                "message": message,
                "retryable": false,
            } });
        }
        if let Some(error) = body.get_mut("error").and_then(Value::as_object_mut) {
            let merged = error
                .entry("details")
                .or_insert_with(|| Value::Object(Default::default()));
            if !merged.is_object() {
                *merged = Value::Object(Default::default());
            }
            if let Some(merged) = merged.as_object_mut() {
                for (key, value) in details {
                    merged.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
        }
    }
    (status, body)
}

/// The wire code an envelope-less owner refusal stands for, by its HTTP status.
fn owner_status_code(status: u16) -> &'static str {
    match status {
        400 => "INVALID_REQUEST",
        401 => "UNAUTHORIZED",
        403 => "FORBIDDEN",
        404 => "NOT_FOUND",
        409 => "CONFLICT",
        410 => "TARGET_EXPIRED",
        413 => "PAYLOAD_TOO_LARGE",
        422 => "UNSUPPORTED",
        504 => "TIMEOUT",
        _ => "PAIRED_HOST_REMOTE_ERROR",
    }
}

fn transport_refusal(error: &ClientError, read: bool, host: &HostView) -> Refusal {
    let scoped = transport_error(error, read);
    let cause = match error.code.as_str() {
        "HOST_UNAVAILABLE" | "REPAIR_REQUIRED" if scoped.code == ScopeErrorCode::Unsupported => {
            Some("repairRequired")
        }
        _ => None,
    };
    let mut refused = refusal(scoped.code, &scoped.message, host_details(host, cause));
    if let Some(error) = refused.body.get_mut("error") {
        error["retryable"] = Value::Bool(scoped.retryable);
    }
    refused
}

fn host_details(host: &HostView, cause: Option<&str>) -> serde_json::Map<String, Value> {
    let mut details = serde_json::Map::new();
    details.insert("hostId".into(), Value::from(host.host_id.as_str()));
    details.insert("hostLabel".into(), Value::from(host.display_label.as_str()));
    if let Some(cause) = cause {
        details.insert("cause".into(), Value::from(cause));
    }
    details
}

fn invalid(message: String) -> Refusal {
    refusal(ScopeErrorCode::InvalidRequest, &message, Default::default())
}

fn refusal(
    code: ScopeErrorCode,
    message: &str,
    details: serde_json::Map<String, Value>,
) -> Refusal {
    use crate::remote::machine_protocol::{ErrorEnvelope, MachineError};
    let envelope = ErrorEnvelope {
        error: MachineError {
            code: crate::remote::server::reference_chat_wire_code(code).into(),
            message: message.into(),
            retryable: matches!(
                code,
                ScopeErrorCode::Timeout | ScopeErrorCode::InventoryIncomplete
            ),
            request_id: uuid::Uuid::new_v4().to_string(),
            details,
        },
    };
    Refusal {
        status: crate::remote::server::reference_chat_status(code).as_u16(),
        body: serde_json::to_value(envelope).expect("an error envelope serializes"),
    }
}

#[cfg(test)]
#[path = "structured_chat_forward_tests.rs"]
mod tests;
