//! The desktop chat lens over one pane. The daemon owns the panes and the reference-chat input
//! queue. Reads reuse its connection; mutations use an independent one and need no network listener.

use std::sync::Arc;

use tauri::State;

use crate::daemon::protocol::{
    DesktopReferenceChatIdentity, DesktopReferenceChatReply, DesktopReferenceChatRequest,
};
use crate::daemon::DaemonClient;
use crate::ipc::IpcError;

pub use ferryx_reference_chat::ipc_reference_chat::DesktopChatFileReply;
#[allow(unused_imports)]
pub(crate) use ferryx_reference_chat::ipc_reference_chat::{
    daemon_failure, identity_from, reply_from,
};

#[tauri::command]
pub async fn cmd_desktop_reference_chat_identity(
    daemon: State<'_, Arc<DaemonClient>>,
) -> Result<DesktopReferenceChatIdentity, IpcError> {
    ferryx_reference_chat::ipc_reference_chat::desktop_reference_chat_identity(daemon.inner()).await
}

#[tauri::command]
pub async fn cmd_desktop_reference_chat(
    daemon: State<'_, Arc<DaemonClient>>,
    request: DesktopReferenceChatRequest,
) -> Result<DesktopReferenceChatReply, IpcError> {
    ferryx_reference_chat::ipc_reference_chat::desktop_reference_chat(daemon.inner(), request).await
}

#[tauri::command]
pub async fn cmd_desktop_reference_chat_file_stage(
    daemon: State<'_, Arc<DaemonClient>>,
    session_id: String,
    params: serde_json::Value,
) -> Result<DesktopChatFileReply, IpcError> {
    ferryx_reference_chat::ipc_reference_chat::desktop_reference_chat_file_stage(
        daemon.inner(),
        session_id,
        params,
    )
    .await
}

#[tauri::command]
pub async fn cmd_desktop_reference_chat_file_remove(
    daemon: State<'_, Arc<DaemonClient>>,
    session_id: String,
    attachment_id: String,
) -> Result<DesktopChatFileReply, IpcError> {
    ferryx_reference_chat::ipc_reference_chat::desktop_reference_chat_file_remove(
        daemon.inner(),
        session_id,
        attachment_id,
    )
    .await
}
