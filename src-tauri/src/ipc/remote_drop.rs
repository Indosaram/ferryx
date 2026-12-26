//! Desktop Tauri command shims for remote dropped-file uploads. Path validation, cancellation
//! tracking, platform detection, SSH drop uploads, and unit tests live in
//! [`ferryx_ssh::remote_drop`]; only the paired-host (`daemon:`) upload loop remains here because
//! `ferryx-paired-host-runtime` sits above `ferryx-ssh`.

use crate::daemon::client::DaemonClient;
use crate::ipc::error::{IpcError, IpcErrorCode};
use ferryx_ssh::remote_drop::{
    platform_for_remote_files, read_dropped_file_bytes, run_cancellable_drop_upload,
    upload_cancelled_error, upload_ssh_dropped_files, DropCancelToken,
};
use std::sync::Arc;
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, Runtime, State};

pub use ferryx_ssh::remote_drop::{
    cancel_drop_upload, is_windows_style_path, DropUploadProgress, RemoteDropUploadResult,
    RemoteDroppedFile, ValidatedFile,
};

#[tauri::command]
pub async fn cmd_remote_upload_cancel(upload_id: String) -> Result<bool, IpcError> {
    Ok(cancel_drop_upload(&upload_id))
}

#[tauri::command]
pub async fn cmd_remote_upload_dropped_files<R: Runtime>(
    app: AppHandle<R>,
    daemon: State<'_, Arc<DaemonClient>>,
    workspace_id: String,
    upload_id: String,
    paths: Vec<String>,
    progress: Channel<DropUploadProgress>,
) -> Result<Option<RemoteDropUploadResult>, IpcError> {
    let daemon = Arc::clone(daemon.inner());
    let upload_id_for_run = upload_id.clone();
    run_cancellable_drop_upload(
        &upload_id_for_run,
        paths,
        move |files, aggregate_total, cancel_token| async move {
            upload_all_files(
                app,
                daemon,
                UploadFilesParams {
                    workspace_id,
                    upload_id,
                    files,
                    aggregate_total,
                    progress,
                    cancel_token,
                },
            )
            .await
        },
    )
    .await
}

struct UploadFilesParams {
    workspace_id: String,
    upload_id: String,
    files: Vec<ValidatedFile>,
    aggregate_total: u64,
    progress: Channel<DropUploadProgress>,
    cancel_token: DropCancelToken,
}

async fn upload_all_files<R: Runtime>(
    app: AppHandle<R>,
    daemon: Arc<DaemonClient>,
    params: UploadFilesParams,
) -> Result<RemoteDropUploadResult, IpcError> {
    let UploadFilesParams {
        workspace_id,
        upload_id,
        files,
        aggregate_total,
        progress,
        cancel_token,
    } = params;

    if workspace_id.starts_with("ssh:") {
        let store = crate::ipc::ssh::get_ssh_store_path(&app)?;
        upload_ssh_dropped_files(
            store,
            workspace_id,
            upload_id,
            files,
            aggregate_total,
            cancel_token,
            move |update| {
                let _ = progress.send(update);
            },
        )
        .await
    } else if workspace_id.starts_with("daemon:") {
        let data_dir = app
            .path()
            .app_data_dir()
            .map_err(|e| IpcError::internal(e.to_string()))?;

        let _host =
            crate::paired_host::upload::resolve_paired_host(&daemon, &data_dir, &workspace_id)
                .await?;

        let total_files = files.len();
        let mut uploaded_files = Vec::with_capacity(total_files);
        let mut aggregate_sent = 0u64;

        for (idx, item) in files.into_iter().enumerate() {
            if cancel_token.is_cancelled() {
                return Err(upload_cancelled_error());
            }

            let bytes = read_dropped_file_bytes(item.local_path.clone()).await?;
            let file_size = bytes.len() as u64;
            let current_agg = aggregate_sent;
            let progress_chan = progress.clone();
            let up_id = upload_id.clone();

            let progress_fn = move |sent_file_bytes: u64| {
                let _ = progress_chan.send(DropUploadProgress {
                    upload_id: up_id.clone(),
                    file_index: idx,
                    total_files,
                    file_sent_bytes: sent_file_bytes,
                    file_total_bytes: file_size,
                    aggregate_sent_bytes: current_agg + sent_file_bytes,
                    aggregate_total_bytes: aggregate_total,
                });
            };

            let remote_path = crate::paired_host::upload::upload_temp_bytes_with_progress(
                &daemon,
                &data_dir,
                &workspace_id,
                &item.file_name,
                bytes,
                progress_fn,
            )
            .await?;

            aggregate_sent += file_size;

            uploaded_files.push(RemoteDroppedFile {
                local_path: item.local_path,
                remote_path,
                byte_length: file_size as usize,
            });
        }

        let platform = platform_for_remote_files(&uploaded_files);
        Ok(RemoteDropUploadResult {
            platform,
            files: uploaded_files,
        })
    } else {
        Err(IpcError::new(
            IpcErrorCode::Unsupported,
            "Remote drop upload is supported only for ssh: and daemon: workspaces",
        ))
    }
}
