//! Thin `src-tauri` clipboard-image facade over [`ferryx_foundation::paste_storage`] and
//! [`ferryx_native_terminal_host::clipboard_image`], plus the desktop `cmd_local_paste_clipboard_image`
//! Tauri command.

pub use ferryx_foundation::paste_storage::{
    default_paste_dir, legacy_safe_drop_file_name, prune_old_paste_files, sanitize_drop_file_name,
    save_paste_chunk, save_paste_chunk_in_dir, save_paste_chunk_v2, save_paste_chunk_v2_in_dir,
    save_paste_file, save_paste_file_in_dir, validate_drop_file_name, validate_paste_file_name,
    validate_upload_id, PasteUploadDestination, MAX_REMOTE_DROP_FILE_BYTES,
};

#[cfg(feature = "native-terminal")]
pub use ferryx_native_terminal_host::clipboard_image::*;

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_local_paste_clipboard_image<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    session_id: Option<String>,
    agent_paste: Option<bool>,
) -> Result<Option<LocalClipboardImagePaste>, ferryx_foundation::ipc_error::IpcError> {
    use tauri::Manager;
    let daemon = session_id.as_ref().map(|_| {
        app.state::<std::sync::Arc<crate::daemon::client::DaemonClient>>()
            .inner()
            .clone()
    });
    let detect = |id: String| {
        let daemon = daemon.clone();
        async move {
            match daemon {
                Some(daemon) => daemon.detect_manual_ssh(&id).await,
                None => Ok(None),
            }
        }
    };
    if agent_paste == Some(true)
        && agent_reads_clipboard_itself(session_id.clone(), &detect).await?
    {
        // None makes the pane forward the paste chord, so the agent attaches the image itself.
        return Ok(None);
    }
    let Some(image) = read_clipboard_image_for_app(&app).await? else {
        return Ok(None);
    };
    paste_image_for_session(image, session_id, detect, |ssh, name, bytes| async move {
        let target = crate::ssh::manual::target_for(&ssh)?;
        crate::ssh::manual::upload(&target, &name, bytes).await
    })
    .await
    .map(Some)
}
