//! Commands over [`ferryx_mobile_ffi::media_proxy`], the loopback HTTP Range media proxy.

use ferryx_mobile_ffi::attach_bridge::CommandError;
use ferryx_mobile_ffi::media_proxy::{self as core, MediaStreamStartRequest, MediaStreamStarted};

use crate::attach_bridge::attach_dir;

/// Starts a loopback HTTP Range proxy for one E2E-encrypted remote media stream on the mobile app.
#[tauri::command]
pub async fn media_stream_start(
    app: tauri::AppHandle,
    request: MediaStreamStartRequest,
) -> Result<MediaStreamStarted, CommandError> {
    Ok(core::start_stream(&attach_dir(&app)?, request).await?)
}

/// Stops an active loopback media stream proxy and tears down all active connections.
#[tauri::command]
pub async fn media_stream_stop(stream_id: String) -> Result<(), CommandError> {
    core::stop_stream(&stream_id);
    Ok(())
}
