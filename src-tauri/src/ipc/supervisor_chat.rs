//! Owning lane: lane 5 (plan `goat-supervisor-lease-chat-ui` rev 4): add its tests here. The
//! desktop UI's one supervisor chat command: `cmd_supervisor_chat(op)` sends
//! `DaemonRequest::SupervisorChatV1` and returns the op's answer (`ferryx_hub::supervisor_chat::ops`
//! documents each). A refusal keeps its structured `{code, message, details}`. The command and its
//! registration in `lib.rs` are frozen by Task 1.
use std::sync::Arc;

use ferryx_hub::supervisor_chat::ops::ChatOp;

use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::ipc::error::{IpcError, IpcErrorCode};

/// Runs one supervisor chat op through the daemon (forwarded or queued there on a standby).
#[tauri::command]
pub async fn cmd_supervisor_chat(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    op: ChatOp,
) -> Result<serde_json::Value, IpcError> {
    chat_from(
        daemon_client
            .send_request(DaemonRequest::SupervisorChatV1 { op })
            .await?,
    )
}

fn chat_from(response: DaemonResponse) -> Result<serde_json::Value, IpcError> {
    match response {
        DaemonResponse::SupervisorChatOk { value } => Ok(value),
        // A daemon that predates the op answers without a code: it needs a restart.
        DaemonResponse::Error {
            code: None,
            ..
        } => Err(IpcError::new(
            IpcErrorCode::DaemonUpgradeRequired,
            "The running Ferryx daemon predates supervisor chat; it appears after the daemon restarts",
        )),
        DaemonResponse::Error {
            message,
            code: Some(code),
            details,
        } => {
            let mut error = IpcError::new(IpcErrorCode::from_code_str(&code), message);
            error.details = details;
            Err(error)
        }
        _ => Err(IpcError::internal(
            "Unexpected daemon supervisor chat response",
        )),
    }
}
