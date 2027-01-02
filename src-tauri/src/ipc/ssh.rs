//! Desktop Tauri commands for SSH host inventory, config import, credentials, Tailscale SSH
//! sync, and remote worktree management. Pure SSH store/config/credential/worktree logic lives
//! in [`ferryx_ssh::ipc_ssh`] and Tailscale sync lives in
//! [`ferryx_remote_direct::tailscale_ssh_sync`].

#[cfg(feature = "desktop")]
use crate::ipc::{run_blocking, IpcError, IpcErrorCode};
#[cfg(feature = "desktop")]
use crate::ssh::SshHost;
#[cfg(feature = "desktop")]
use std::path::PathBuf;
#[cfg(feature = "desktop")]
use tauri::{AppHandle, Manager, Runtime};

#[allow(unused_imports)]
pub(crate) use ferryx_paired_host_runtime::ssh_install::{
    daemon_install_origin, node_install_command, node_install_failure, node_install_stderr_tail,
    node_install_stdin, parse_node_install_report, validate_install_origin, NodeInstallMode,
    NODE_INSTALL_TIMEOUT,
};
pub use ferryx_paired_host_runtime::ssh_install::{
    install_ferryx_daemon, node_install_version, SshNodeEnrollment, SshNodeInstallReport,
    SshNodeService, SSH_NODE_INSTALL_FAILED,
};
pub use ferryx_ssh::ipc_ssh::*;

#[cfg(feature = "desktop")]
pub(crate) fn get_ssh_store_path<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf, IpcError> {
    if let Some(dir) = std::env::var_os("FERRYX_DATA_DIR") {
        return Ok(PathBuf::from(dir).join("ssh_hosts.json"));
    }
    let app_dir = app.path().app_data_dir().map_err(|e| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("Failed to resolve app data dir: {}", e),
        )
    })?;
    Ok(ssh_store_path_for(
        &app_dir,
        crate::daemon::server::is_dev_runtime(),
    ))
}

#[cfg(feature = "desktop")]
pub fn resolve_home_dir<R: Runtime>(app: &AppHandle<R>) -> Option<PathBuf> {
    app.path().home_dir().ok().or_else(|| {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
    })
}

#[cfg(feature = "desktop")]
pub fn system_ssh_config_path<R: Runtime>(app: &AppHandle<R>) -> Option<PathBuf> {
    resolve_home_dir(app).map(|home| home.join(".ssh").join("config"))
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_read_system_config<R: Runtime>(
    app: AppHandle<R>,
    config_path: Option<String>,
) -> Result<SystemSshConfigResult, IpcError> {
    run_blocking(move || {
        let home = resolve_home_dir(&app);
        let selected = config_path
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|raw| expand_tilde_path(raw, home.as_deref()));

        let Some(path) = selected.or_else(|| system_ssh_config_path(&app)) else {
            return Ok(SystemSshConfigResult {
                path: String::new(),
                exists: false,
                raw_text: String::new(),
                hosts: Vec::new(),
            });
        };

        read_ssh_config_file(&path)
    })
    .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_list_hosts<R: Runtime>(app: AppHandle<R>) -> Result<Vec<SshHost>, IpcError> {
    let path = get_ssh_store_path(&app)?;
    run_blocking(move || Ok(load_store(&path)?.hosts)).await
}

/// One resource sample from an SSH host named by its store id.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_host_resources<R: Runtime>(
    app: AppHandle<R>,
    host_id: String,
) -> Result<crate::daemon::resource_usage::HostResourceSnapshot, IpcError> {
    let path = get_ssh_store_path(&app)?;
    host_resources(path, host_id).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_host_processes<R: Runtime>(
    app: AppHandle<R>,
    host_id: String,
) -> Result<crate::daemon::resource_usage::ProcessListSnapshot, IpcError> {
    let path = get_ssh_store_path(&app)?;
    host_processes(path, host_id).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_host_kill_process<R: Runtime>(
    app: AppHandle<R>,
    host_id: String,
    pid: u32,
    started_at: Option<u64>,
) -> Result<(), IpcError> {
    let path = get_ssh_store_path(&app)?;
    host_kill_process(path, host_id, pid, started_at).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_import_config<R: Runtime>(
    app: AppHandle<R>,
    config_text: String,
) -> Result<Vec<SshHost>, IpcError> {
    let path = get_ssh_store_path(&app)?;
    run_blocking(move || import_config_into_store(&path, &config_text)).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_update_host<R: Runtime>(
    app: AppHandle<R>,
    host: SshHost,
) -> Result<Vec<SshHost>, IpcError> {
    let path = get_ssh_store_path(&app)?;
    let reap_disabled = (host.disabled == Some(true)).then(|| host.id.clone());
    let result = run_blocking(move || update_host_in_store(&path, host)).await?;
    if let Some(host_id) = reap_disabled {
        crate::ipc::remote_localhost_forward::reap_host_best_effort(
            crate::ipc::remote_localhost_forward::RemoteForwardHostKind::Ssh,
            host_id,
        );
    }
    Ok(result)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_delete_host<R: Runtime>(
    app: AppHandle<R>,
    id: String,
) -> Result<Vec<SshHost>, IpcError> {
    let path = get_ssh_store_path(&app)?;
    let reap_id = id.clone();
    let result = run_blocking(move || delete_host_in_store(&path, &id)).await?;
    crate::ipc::remote_localhost_forward::reap_host_best_effort(
        crate::ipc::remote_localhost_forward::RemoteForwardHostKind::Ssh,
        reap_id,
    );
    Ok(result)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_test_connection<R: Runtime>(
    app: AppHandle<R>,
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::client::DaemonClient>>,
    host: SshHost,
    candidate_password: Option<crate::ssh::password::Password>,
) -> Result<SshTargetSummary, IpcError> {
    let path = get_ssh_store_path(&app)?;
    test_connection_with_daemon(
        path,
        daemon_client.inner().as_ref(),
        host,
        candidate_password,
    )
    .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_set_password(
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::client::DaemonClient>>,
    host: SshHost,
    password: crate::ssh::password::Password,
) -> Result<(), IpcError> {
    set_password_in_daemon(daemon_client.inner().as_ref(), host, password).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_clear_password(
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::client::DaemonClient>>,
    host: SshHost,
) -> Result<(), IpcError> {
    let _transaction = lock_ssh_credential_transaction(&host).await;
    clear_password_in_daemon(daemon_client.inner().as_ref(), host).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_prepare_integration(host: SshHost) -> Result<(), IpcError> {
    crate::ssh::direct::ensure_remote_extension_installed(&host).await
}

#[cfg(feature = "desktop")]
/// Deletes the Ferryx agent-state extension from the stored host `host_id`, file by file, only
/// where it is still byte-for-byte a payload Ferryx wrote.
#[tauri::command]
pub async fn cmd_ssh_remove_integration<R: Runtime>(
    app: AppHandle<R>,
    host_id: String,
) -> Result<crate::ssh::operations::RemoteRemovalReport, IpcError> {
    let path = get_ssh_store_path(&app)?;
    remove_integration_by_host_id(path, host_id).await
}

#[cfg(feature = "desktop")]
/// Installs the Ferryx CLI on a stored SSH host and enrolls it with a one-time install key.
#[tauri::command]
pub async fn cmd_ssh_install_ferryx_node<R: Runtime>(
    app: AppHandle<R>,
    host_id: String,
    account_origin: String,
    install_key: String,
) -> Result<SshNodeInstallReport, IpcError> {
    let origin = validate_install_origin(&account_origin)?;
    let input = node_install_stdin(&install_key)?;
    let path = get_ssh_store_path(&app)?;
    let host = run_blocking(move || crate::ssh::projects::enabled_host(&path, &host_id)).await?;
    let executor = crate::ssh::runtime::detect(&host)
        .await
        .map_err(|error| node_install_failure(error, &install_key))?
        .executor;
    let command = node_install_command(executor, &origin, NodeInstallMode::Account);
    let plan = crate::ssh::direct::ssh_plan(&host, command, false)?;
    let output = crate::ssh::direct::bounded_output_with_stdin(&plan, NODE_INSTALL_TIMEOUT, input)
        .await
        .map_err(|error| node_install_failure(error, &install_key))?;
    parse_node_install_report(&output)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_sync_tailscale<R: Runtime>(
    app: AppHandle<R>,
) -> Result<SshTailscaleSyncResult, IpcError> {
    let path = get_ssh_store_path(&app)?;
    ferryx_remote_direct::tailscale_ssh_sync::sync_tailscale(path).await
}

#[cfg(feature = "desktop")]
/// Whether the daemon is installing Ferryx on the SSH host of `workspace_id` right now.
#[tauri::command]
pub async fn cmd_ssh_helper_update_state<R: Runtime>(
    app: AppHandle<R>,
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::client::DaemonClient>>,
    workspace_id: String,
) -> Result<HelperUpdateState, IpcError> {
    let store = get_ssh_store_path(&app)?;
    let (_, host) =
        run_blocking(move || crate::ssh::projects::resolve(&store, &workspace_id)).await?;
    let phase = daemon_client.ssh_install_progress(host.id.clone()).await?;
    Ok(HelperUpdateState {
        host_id: host.id,
        phase,
    })
}

#[cfg(feature = "desktop")]
/// Copies the clipboard image to the SSH host that owns `workspace_id` so the remote agent can
/// open it, and answers with the path to paste. `Ok(None)` means the clipboard held nothing the
/// remote could use, which leaves the caller on its local paste chord.
#[tauri::command]
pub async fn cmd_ssh_paste_clipboard_image<R: Runtime>(
    app: AppHandle<R>,
    workspace_id: String,
) -> Result<Option<SshClipboardImagePaste>, IpcError> {
    let store = get_ssh_store_path(&app)?;
    let (_, host) =
        run_blocking(move || crate::ssh::projects::resolve(&store, &workspace_id)).await?;
    let Some(image) = crate::clipboard_image::read_clipboard_image_for_app(&app).await? else {
        return Ok(None);
    };
    let byte_length = image.bytes.len();
    if byte_length > crate::clipboard_image::MAX_CLIPBOARD_IMAGE_BYTES {
        return Err(IpcError::new(
            IpcErrorCode::Unsupported,
            format!(
                "Clipboard image is {} MiB, above the {} MiB a remote paste may transfer",
                byte_length / (1024 * 1024),
                crate::clipboard_image::MAX_CLIPBOARD_IMAGE_BYTES / (1024 * 1024)
            ),
        ));
    }
    let file_name = format!("{}.{}", uuid::Uuid::new_v4(), image.extension);
    let remote_path = crate::ssh::direct::upload_temp_file(&host, &file_name, image.bytes).await?;
    Ok(Some(SshClipboardImagePaste {
        remote_path,
        byte_length,
    }))
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_list_remote_worktrees<R: Runtime>(
    app: AppHandle<R>,
    workspace_id: String,
) -> Result<Vec<crate::ssh::worktree::RemoteWorktree>, IpcError> {
    let store = get_ssh_store_path(&app)?;
    list_remote_worktrees(store, workspace_id).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_create_remote_worktree<R: Runtime>(
    app: AppHandle<R>,
    workspace_id: String,
    slug: String,
    base_ref: Option<String>,
) -> Result<crate::ssh::worktree::RemoteWorktree, IpcError> {
    let store = get_ssh_store_path(&app)?;
    let created =
        create_remote_worktree(store, workspace_id.clone(), slug.clone(), base_ref).await?;
    let identity = crate::worktree::WorktreeIdentity {
        ws_id: workspace_id.clone(),
        slug,
    };
    crate::ipc::worktree::emit_worktree_changed(
        &app,
        workspace_id,
        identity,
        crate::ipc::worktree::WorktreeChangeKind::Created,
    )?;
    Ok(created)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_preview_remote_worktree_delete<R: Runtime>(
    app: AppHandle<R>,
    workspace_id: String,
    path: String,
) -> Result<crate::worktree::BranchDeletionPreview, IpcError> {
    let store = get_ssh_store_path(&app)?;
    preview_remote_worktree_delete(store, workspace_id, path).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_ssh_delete_remote_worktree<R: Runtime>(
    app: AppHandle<R>,
    workspace_id: String,
    path: String,
    force: Option<bool>,
) -> Result<(), IpcError> {
    let store = get_ssh_store_path(&app)?;
    let slug =
        delete_remote_worktree(store, workspace_id.clone(), path, force.unwrap_or(false)).await?;
    let identity = crate::worktree::WorktreeIdentity {
        ws_id: workspace_id.clone(),
        slug,
    };
    crate::ipc::worktree::emit_worktree_changed(
        &app,
        workspace_id,
        identity,
        crate::ipc::worktree::WorktreeChangeKind::Deleted,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_install_version_matches_app_package_version() {
        assert_eq!(node_install_version(), env!("CARGO_PKG_VERSION"));
    }
}
