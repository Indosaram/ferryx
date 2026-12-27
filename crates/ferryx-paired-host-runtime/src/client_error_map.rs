//! Projects a paired-host [`ClientError`] into an [`IpcError`] with structured metadata.

use crate::client::ClientError;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_foundation::scoped_contracts::Epoch;

pub fn map_client_error(
    err: &ClientError,
    host_id: Option<&str>,
    generation: Option<Epoch>,
) -> IpcError {
    let code = IpcErrorCode::from_code_str(&err.code);
    let message = err
        .machine_error
        .as_ref()
        .map(|m| m.message.clone())
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| err.code.clone());

    let mut details = serde_json::Map::new();
    if let Some(ref req_id) = err.request_id {
        details.insert(
            "requestId".to_string(),
            serde_json::Value::String(req_id.clone()),
        );
    } else if let Some(ref me) = err.machine_error {
        if !me.request_id.is_empty() {
            details.insert(
                "requestId".to_string(),
                serde_json::Value::String(me.request_id.clone()),
            );
        }
    }

    let ambiguous =
        err.ambiguous || matches!(err.code.as_str(), "TIMEOUT" | "OPERATION_OUTCOME_UNKNOWN");
    details.insert("ambiguous".to_string(), serde_json::Value::Bool(ambiguous));

    if let Some(ref me) = err.machine_error {
        if let Ok(val) = serde_json::to_value(me) {
            details.insert("machineError".to_string(), val);
        }
    }

    if let Some(h) = host_id {
        details.insert(
            "hostId".to_string(),
            serde_json::Value::String(h.to_string()),
        );
    }

    if let Some(g) = generation {
        details.insert("generation".to_string(), serde_json::json!(g));
    }

    IpcError::new(code, message).with_details(serde_json::Value::Object(details))
}
