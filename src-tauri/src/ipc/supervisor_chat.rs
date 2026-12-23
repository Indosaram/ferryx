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
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    chat_from(
        super::supervisor::send(
            &daemon_client,
            DaemonRequest::SupervisorChatV1 { op, supervisor_id },
        )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_passes_through_and_a_refusal_keeps_its_hub_code() {
        let value = serde_json::json!({"status": "queued", "requestId": "r-1"});
        assert_eq!(
            chat_from(DaemonResponse::SupervisorChatOk {
                value: value.clone()
            })
            .expect("answer"),
            value
        );

        let failure = ferryx_hub::supervisor::request::RequestFailure {
            holder: Some((Some("mach-a".into()), Some("Desk A".into()))),
            ..ferryx_hub::supervisor::request::RequestFailure::new(
                ferryx_hub::supervisor_chat::ops::SUPERVISOR_STANDBY,
                "Desk A runs the supervisor; this machine is on standby",
            )
        };
        let refused = chat_from(DaemonResponse::Error {
            message: failure.message.clone(),
            code: Some(failure.code.clone()),
            details: Some(failure.to_json()),
        })
        .expect_err("refused");
        let details = refused.details.expect("structured details");
        assert_eq!(details["code"], "SUPERVISOR_STANDBY");
        assert_eq!(details["status"], 409);
        assert_eq!(details["holderMachineId"], "mach-a");
        assert_eq!(details["holderLabel"], "Desk A");
    }

    #[test]
    fn a_daemon_that_predates_supervisor_chat_asks_for_its_restart() {
        let refused = chat_from(DaemonResponse::Error {
            message: "unknown request".into(),
            code: None,
            details: None,
        })
        .expect_err("refused");
        assert_eq!(refused.code, IpcErrorCode::DaemonUpgradeRequired);
    }
}
