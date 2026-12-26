//! Best-effort startup trace: append-only `<runtime>/boot-trace.log`, safe to ignore.

use serde::Deserialize;

use crate::ipc::error::IpcError;
use crate::ipc::run_blocking;

pub use ferryx_foundation::boot_trace::{
    append_boot_trace, boot_trace_path, BOOT_TRACE_MAX_BYTES,
};

#[derive(Deserialize)]
pub struct BootTraceRequest {
    pub stage: String,
    #[serde(default)]
    pub details: serde_json::Value,
}

#[tauri::command]
pub async fn cmd_boot_trace(request: BootTraceRequest) -> Result<(), IpcError> {
    run_blocking(move || {
        append_boot_trace(
            &boot_trace_path(),
            &request.stage,
            &request.details,
            BOOT_TRACE_MAX_BYTES,
        )
    })
    .await
}
