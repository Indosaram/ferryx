use crate::daemon::protocol::TerminalStartup;
use crate::worktree::WorktreeIdentity;
use serde::Deserialize;
use serde::Serialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SpawnTerminalRequest {
    pub workspace_id: String,
    pub worktree: Option<WorktreeIdentity>,
    /// Optional inherited CWD for an Orca split/restore. The command validates that
    /// this path exists and remains inside the resolved worktree before spawning.
    pub cwd: Option<PathBuf>,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub client_request_id: Option<String>,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub startup: Option<TerminalStartup>,
    /// Spawn inheriting the live working directory of an existing backend session so
    /// split/restore paths do not need a separate getTerminalCwd round trip first.
    /// Ignored when `cwd` is explicitly provided.
    #[serde(default)]
    pub inherit_from_session_id: Option<String>,
    #[serde(default)]
    pub create_only: Option<bool>,
    #[serde(default)]
    pub prepared_local_split: Option<crate::daemon::protocol::PreparedLocalSplit>,
    #[serde(default)]
    pub remaining_ms: Option<u64>,
    /// GUI-minted canonical UUID for the new session so the pane can mount before
    /// the daemon replies. The response `sessionId` is authoritative (older daemons
    /// ignore this and mint their own).
    #[serde(default)]
    pub session_id: Option<String>,
}

use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

const INPUT_HELD_CODE: &str = "INPUT_HELD";

/// A write the daemon refused because another device holds the session's input.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InputHeld {
    pub session_id: String,
    pub holder: String,
}

fn input_held() -> &'static tokio::sync::broadcast::Sender<InputHeld> {
    static SENDER: std::sync::LazyLock<tokio::sync::broadcast::Sender<InputHeld>> =
        std::sync::LazyLock::new(|| tokio::sync::broadcast::channel(16).0);
    &SENDER
}

/// Every refused write of this process, whichever path typed it (keys, wheel, paste, webview),
/// so the app can show who holds the input.
pub fn subscribe_input_held() -> tokio::sync::broadcast::Receiver<InputHeld> {
    input_held().subscribe()
}

pub fn report_input_held(session_id: &str, result: &Result<(), IpcError>) {
    let Err(error) = result else {
        return;
    };
    if error.code.to_string() != INPUT_HELD_CODE {
        return;
    }
    let holder = error
        .details
        .as_ref()
        .and_then(|details| details["holder"].as_str())
        .unwrap_or("another device");
    // No subscriber (CLI) is not an error.
    let _ = input_held().send(InputHeld {
        session_id: session_id.to_owned(),
        holder: holder.to_owned(),
    });
}

pub fn remote_control_result(
    reply: crate::daemon::protocol::DaemonResponse,
) -> Result<(), IpcError> {
    use crate::daemon::protocol::DaemonResponse;
    match reply {
        DaemonResponse::WriteOk | DaemonResponse::ResizeOk => Ok(()),
        DaemonResponse::RemoteSessionError { failure } => {
            Err(IpcError::internal(failure.to_string()).with_details(
                serde_json::to_value(failure).map_err(|e| IpcError::internal(e.to_string()))?,
            ))
        }
        DaemonResponse::Error {
            message,
            code: Some(code),
            details,
        } if code == INPUT_HELD_CODE => {
            let mut error = IpcError::new(IpcErrorCode::from_code_str(&code), message);
            error.details = details;
            Err(error)
        }
        DaemonResponse::Error { message, .. } => Err(IpcError::internal(message)),
        _ => Err(IpcError::internal("Unexpected remote control response")),
    }
}
