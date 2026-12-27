use crate::ipc::IpcError;
use crate::native_terminal::surface_host::NativeTerminalSurfaceHostState;

#[allow(unused_imports)]
pub(crate) use ferryx_native_terminal_host::hyperlink::normalize_local_file_uri;
pub use ferryx_native_terminal_host::hyperlink::NativeTerminalContextProbeReceipt;

#[tauri::command]
pub async fn cmd_native_terminal_context_probe(
    state: tauri::State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    col: Option<u16>,
    row: Option<u16>,
) -> Result<NativeTerminalContextProbeReceipt, IpcError> {
    ferryx_native_terminal_host::hyperlink::context_probe(state.inner(), &session_id, col, row)
}

#[tauri::command]
pub async fn cmd_native_terminal_hyperlink_at(
    state: tauri::State<'_, NativeTerminalSurfaceHostState>,
    session_id: String,
    col: u16,
    row: u16,
) -> Result<Option<String>, IpcError> {
    ferryx_native_terminal_host::hyperlink::hyperlink_at(state.inner(), &session_id, col, row)
}
