//! Projects a paired-host [`ClientError`] into an [`IpcError`] with structured metadata.

use crate::client::ClientError;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_foundation::scoped_contracts::Epoch;

fn default_local_error_message(code: &str) -> Option<&'static str> {
    match code {
        "TIMEOUT" => Some("The paired host did not answer in time."),
        "HOST_UNAVAILABLE" => Some("The paired host is currently unreachable."),
        "MACHINE_OFFLINE" => Some("The paired machine is offline."),
        "MACHINE_SERVICE_UNAVAILABLE" => {
            Some("The paired machine's background service is unavailable.")
        }
        "OPERATION_OUTCOME_UNKNOWN" => {
            Some("The request timed out before the paired host confirmed the result.")
        }
        "RATE_LIMITED" => Some("Too many requests to the relay. Retry in a moment."),
        "REPAIR_REQUIRED" => Some("This machine needs to be paired again."),
        "PAIRED_HOST_STALE_GENERATION" => {
            Some("The pairing changed while this request was in flight.")
        }
        "PAIRED_HOST_WRONG_MACHINE" => Some("A different machine answered for this pairing."),
        "PAIRED_HOST_INVALID_RESPONSE" => {
            Some("The paired host returned a response Ferryx could not read.")
        }
        _ => None,
    }
}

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
        .unwrap_or_else(|| {
            default_local_error_message(&err.code)
                .map(str::to_owned)
                .unwrap_or_else(|| err.code.clone())
        });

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
