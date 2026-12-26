//! Owning lane: lane 5 (plan `goat-supervisor-lease-chat-ui` rev 4): add its tests here. The
//! desktop UI's one supervisor chat command: `cmd_supervisor_chat(op)` sends
//! `DaemonRequest::SupervisorChatV1` and returns the op's answer (`ferryx_hub::supervisor_chat::ops`
//! documents each). A refusal keeps its structured `{code, message, details}`. The command and its
//! registration in `lib.rs` are frozen by Task 1.
//!
//! Pure response decoding and unit tests live in [`ferryx_hub_runtime::ipc_supervisor`].

use std::sync::Arc;

use ferryx_hub::supervisor_chat::ops::ChatOp;

use crate::daemon::client::DaemonClient;
use crate::ipc::error::IpcError;

/// Runs one supervisor chat op through the daemon (forwarded or queued there on a standby).
#[tauri::command]
pub async fn cmd_supervisor_chat(
    daemon_client: tauri::State<'_, Arc<DaemonClient>>,
    op: ChatOp,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::ipc_supervisor::supervisor_chat(
        daemon_client.inner().as_ref(),
        op,
        supervisor_id,
    )
    .await
}
