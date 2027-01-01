//! Commands over [`ferryx_mobile_ffi::attach_bridge`]: the device attach key, the direct-route
//! probe and the machine pins.

use std::path::PathBuf;

use ferryx_mobile_ffi::attach_bridge::{
    self as core, BridgeError, CommandError, NativeDirectProbeRequest, NativeDirectProbeResponse,
};
use tauri::Manager;

pub(crate) fn attach_dir(app: &tauri::AppHandle) -> Result<PathBuf, BridgeError> {
    app.path()
        .app_data_dir()
        .map(|dir| core::attach_dir(&dir))
        .map_err(|_| BridgeError::StoreFailed)
}

/// The public half of this phone's attach key, for account device registration.
#[tauri::command]
pub async fn get_client_attach_public_key(app: tauri::AppHandle) -> Result<String, CommandError> {
    Ok(core::client_public_key(&attach_dir(&app)?).await?)
}

#[tauri::command]
pub async fn native_direct_probe(
    app: tauri::AppHandle,
    request: NativeDirectProbeRequest,
) -> NativeDirectProbeResponse {
    let dir = match attach_dir(&app) {
        Ok(dir) => dir,
        Err(error) => return NativeDirectProbeResponse::failed(error),
    };
    match core::device_identity(&dir).await {
        Ok(identity) => core::probe_direct_route(&dir, &identity, &request).await,
        Err(error) => NativeDirectProbeResponse::failed(error),
    }
}

/// Forgets this phone's pin for `machine_id`. The page calls it only when the user chooses to
/// sign in again after `MACHINE_KEY_CHANGED`, which is their decision to trust the machine anew.
#[tauri::command]
pub async fn clear_machine_attach_pin(
    app: tauri::AppHandle,
    machine_id: String,
) -> Result<(), CommandError> {
    Ok(core::forget_pin(&attach_dir(&app)?, machine_id).await?)
}
