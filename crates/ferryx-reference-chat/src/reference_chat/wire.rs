//! Pure wire-envelope and refusal helpers shared by the reference-chat paired forwarder and
//! desktop bridge without depending on `axum` or `RemoteGatewayState`.

use ferryx_daemon_client::remote::machine_protocol::{ErrorEnvelope, MachineError};
use ferryx_daemon_protocol::protocol::{
    DesktopReferenceChatKind, DesktopReferenceChatReply, DesktopReferenceChatRequest,
};
use ferryx_foundation::scoped_contracts::{
    ScopeError, ScopeErrorCode, TargetRef, ATTACHMENT_MAX_FILE_BYTES,
};
use serde::{Deserialize, Serialize};

use super::types::{ReferenceHistoryCursor, REFERENCE_OUTCOME_UNKNOWN_CODE};

/// The largest mutation envelope a reference-chat route reads off the wire.
///
/// The file lane's payload is base64 over `ATTACHMENT_MAX_FILE_BYTES`, so the envelope bound is
/// derived from that frozen limit rather than declared again; every other mutation is far below
/// it.
pub const REFERENCE_CHAT_MUTATION_MAX_BYTES: usize =
    (ATTACHMENT_MAX_FILE_BYTES as usize / 3) * 4 + 64 * 1024;

/// The query a reference-chat read binds its target with.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceChatReadQuery {
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub owner_id: Option<String>,
    #[serde(default)]
    pub epoch: Option<String>,
    #[serde(default)]
    pub backend_session_id: Option<String>,
    #[serde(default)]
    pub provider_session_id: Option<String>,
    /// The registry entry the pane runs, as the inventory publishes it.
    #[serde(default)]
    pub registry_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub cursor: Option<u64>,
    #[serde(default)]
    pub cursor_stream: Option<String>,
    /// Rev3 replacement anchor, JSON object text. Absent keeps the rev2 page.
    #[serde(default)]
    pub after: Option<String>,
    /// Opaque payload or image ref. Only the payload and image routes read it.
    #[serde(default, rename = "ref")]
    pub payload_ref: Option<String>,
    /// Asks the image route for a small preview instead of the original picture.
    #[serde(default)]
    pub thumbnail: Option<bool>,
    /// Case-insensitive substring query for workspace-files search.
    #[serde(default)]
    pub q: Option<String>,
}

/// The HTTP status code a frozen `ScopeErrorCode` maps to on the reference-chat surface.
pub fn reference_chat_status_code(code: ScopeErrorCode) -> u16 {
    match code {
        ScopeErrorCode::InvalidRequest => 400,
        ScopeErrorCode::Unauthorized => 401,
        ScopeErrorCode::Forbidden | ScopeErrorCode::ProviderOwned => 403,
        ScopeErrorCode::NotFound => 404,
        ScopeErrorCode::TargetExpired => 410,
        ScopeErrorCode::ControlConflict
        | ScopeErrorCode::RequestConflict
        | ScopeErrorCode::OperationOutcomeUnknown => 409,
        ScopeErrorCode::Unsupported | ScopeErrorCode::CaptureUnsupported => 422,
        ScopeErrorCode::InventoryIncomplete => 503,
        ScopeErrorCode::PayloadTooLarge => 413,
        ScopeErrorCode::Timeout => 504,
    }
}

/// The wire string a frozen `ScopeErrorCode` carries.
pub fn reference_chat_wire_code(code: ScopeErrorCode) -> &'static str {
    match code {
        ScopeErrorCode::InvalidRequest => "INVALID_REQUEST",
        ScopeErrorCode::Unauthorized => "UNAUTHORIZED",
        ScopeErrorCode::Forbidden => "FORBIDDEN",
        ScopeErrorCode::NotFound => "NOT_FOUND",
        ScopeErrorCode::TargetExpired => "TARGET_EXPIRED",
        ScopeErrorCode::ControlConflict => "CONTROL_CONFLICT",
        ScopeErrorCode::RequestConflict => "REQUEST_CONFLICT",
        ScopeErrorCode::ProviderOwned => "PROVIDER_OWNED",
        ScopeErrorCode::Unsupported => "UNSUPPORTED",
        ScopeErrorCode::Timeout => "TIMEOUT",
        ScopeErrorCode::InventoryIncomplete => "INVENTORY_INCOMPLETE",
        ScopeErrorCode::PayloadTooLarge => "PAYLOAD_TOO_LARGE",
        ScopeErrorCode::CaptureUnsupported => "CAPTURE_UNSUPPORTED",
        ScopeErrorCode::OperationOutcomeUnknown => REFERENCE_OUTCOME_UNKNOWN_CODE,
    }
}

/// A typed scope refusal, before it becomes a response.
pub fn reference_chat_scope(code: ScopeErrorCode, message: impl Into<String>) -> ScopeError {
    ScopeError {
        code,
        message: message.into(),
        retryable: matches!(
            code,
            ScopeErrorCode::Timeout | ScopeErrorCode::InventoryIncomplete
        ),
        details: serde_json::Value::Null,
    }
}

/// A refusal as a desktop reference-chat reply, for a caller that answers the daemon rather than
/// an HTTP peer.
pub fn reference_chat_refusal_reply(error: &ScopeError) -> DesktopReferenceChatReply {
    let envelope = ErrorEnvelope {
        error: MachineError {
            code: reference_chat_wire_code(error.code).into(),
            message: error.message.clone(),
            retryable: error.retryable,
            request_id: uuid::Uuid::new_v4().to_string(),
            // A forwarded refusal names the owning host and its cause here.
            details: error.details.as_object().cloned().unwrap_or_default(),
        },
    };
    DesktopReferenceChatReply {
        status: reference_chat_status_code(error.code),
        body: serde_json::to_value(envelope).unwrap_or(serde_json::Value::Null),
    }
}

pub fn desktop_reference_mutation_envelope(
    request: &DesktopReferenceChatRequest,
    target: &TargetRef,
) -> serde_json::Value {
    if request.kind == DesktopReferenceChatKind::Control {
        let mut map = serde_json::Map::new();
        map.insert("requestId".into(), serde_json::json!(request.request_id));
        map.insert("target".into(), serde_json::json!(target));
        map.insert(
            "providerSessionId".into(),
            serde_json::json!(request.target.provider_session_id),
        );
        map.insert("registryId".into(), serde_json::json!(request.registry_id));
        if let Some(params) = request.params.as_object() {
            if let Some(control_id) = params.get("controlId") {
                map.insert("controlId".into(), control_id.clone());
            }
            if let Some(value_id) = params.get("valueId") {
                map.insert("valueId".into(), value_id.clone());
            }
        }
        return serde_json::Value::Object(map);
    }
    serde_json::json!({
        "requestId": request.request_id,
        "target": target,
        "providerSessionId": request.target.provider_session_id,
        "registryId": request.registry_id,
        "params": request.params,
    })
}

pub fn desktop_reference_read_query(
    request: &DesktopReferenceChatRequest,
    rebound: Option<&TargetRef>,
) -> Result<ReferenceChatReadQuery, ScopeError> {
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    struct ReadParams {
        #[serde(default)]
        cursor: Option<ReferenceHistoryCursor>,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        after: Option<serde_json::Value>,
        #[serde(default, rename = "ref", alias = "payloadRef", alias = "imageRef")]
        payload_ref: Option<String>,
        #[serde(default)]
        thumbnail: Option<bool>,
        #[serde(default)]
        q: Option<String>,
    }
    let params = match &request.params {
        serde_json::Value::Null => ReadParams::default(),
        value => serde_json::from_value::<ReadParams>(value.clone()).map_err(|error| {
            reference_chat_scope(
                ScopeErrorCode::InvalidRequest,
                format!("the read params are not readable: {error}"),
            )
        })?,
    };
    let after = match params.after {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(text)) => Some(text),
        Some(value) => Some(value.to_string()),
    };
    let target = rebound.unwrap_or(&request.target.target);
    Ok(ReferenceChatReadQuery {
        host_id: Some(target.host_id.clone()),
        owner_id: Some(target.owner_id.clone()),
        epoch: Some(target.epoch.0.to_string()),
        backend_session_id: Some(target.backend_session_id.clone()),
        provider_session_id: request.target.provider_session_id.clone(),
        registry_id: request.registry_id.clone(),
        limit: params.limit,
        cursor: params.cursor.as_ref().map(|cursor| cursor.offset),
        cursor_stream: params.cursor.map(|cursor| cursor.stream_id),
        after,
        payload_ref: params.payload_ref,
        thumbnail: params.thumbnail,
        q: params.q,
    })
}
