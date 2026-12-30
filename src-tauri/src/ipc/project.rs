//! Desktop Tauri commands for local projects, sidebar/layout sync, and path reveal; pure
//! canonical project registration and Git ref parsing live in [`ferryx_worktree::ipc_project`].

#[cfg(feature = "desktop")]
use crate::daemon::DaemonClient;
#[cfg(feature = "desktop")]
use crate::ipc::{run_blocking, IpcError};
#[cfg(feature = "desktop")]
use crate::worktree::WorkspaceRegistry;
pub use ferryx_worktree::ipc_project::{
    derive_workspace_id, initial_project, initial_project_from_path, parse_project_refs,
    project_refs, register_canonical_project, LocalBranch, ProjectBranchesRequest, ProjectRefs,
    RegisterProjectRequest, RegisteredProject, UnregisterProjectRequest,
    LEGACY_DEFAULT_WORKSPACE_ID,
};
#[cfg(feature = "desktop")]
use std::sync::Arc;
#[cfg(feature = "desktop")]
use tauri::State;

#[cfg(feature = "desktop")]
/// Registers a project, enforcing one workspace ID per canonical repository
/// root. Requesting a new ID for an already-registered root is not an error:
/// the existing project is returned, so a client holding a stale ID (such as
/// the legacy `default`) migrates onto the canonical one instead of creating a
/// duplicate alias. Callers must adopt the returned `workspaceId`.
#[tauri::command]
pub async fn cmd_project_register(
    daemon_client: State<'_, Arc<DaemonClient>>,
    registry: State<'_, WorkspaceRegistry>,
    request: RegisterProjectRequest,
) -> Result<RegisteredProject, IpcError> {
    let registry = (*registry).clone();
    let client = daemon_client.inner().clone();
    let registered = run_blocking(move || {
        register_canonical_project(
            &registry,
            &request.repo_path,
            Some(request.workspace_id.as_str()),
        )
    })
    .await?;

    client
        .register_workspace(
            &registered.workspace_id,
            &registered.repo_root.to_string_lossy(),
        )
        .await?;

    Ok(registered)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_project_initial(
    daemon_client: State<'_, Arc<DaemonClient>>,
    registry: State<'_, WorkspaceRegistry>,
) -> Result<RegisteredProject, IpcError> {
    let registry = (*registry).clone();
    let client = daemon_client.inner().clone();
    let registered = run_blocking(move || initial_project(&registry)).await?;

    client
        .register_workspace(
            &registered.workspace_id,
            &registered.repo_root.to_string_lossy(),
        )
        .await?;

    Ok(registered)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_sync_desktop_local_projects(
    daemon_client: State<'_, Arc<DaemonClient>>,
    projects: Vec<crate::remote::workspace_catalog::DesktopLocalProject>,
) -> Result<(), IpcError> {
    daemon_client.sync_desktop_local_projects(projects).await
}

#[cfg(feature = "desktop")]
/// Every workspace this machine's daemon catalog holds, with its root. Read-only; it finds a
/// project registered here by a peer, which never lands in this desktop's own list.
#[tauri::command]
pub async fn cmd_project_catalog(
    daemon_client: State<'_, Arc<DaemonClient>>,
) -> Result<Vec<crate::remote::workspace_catalog::CatalogProject>, IpcError> {
    daemon_client.list_catalog_projects().await
}

#[cfg(feature = "desktop")]
/// Ends this machine's sessions of a workspace and keeps its catalog row: an account sidebar
/// removal takes a project off every machine's sidebar without unregistering it anywhere.
#[tauri::command]
pub async fn cmd_project_close_sessions(
    daemon_client: State<'_, Arc<DaemonClient>>,
    request: UnregisterProjectRequest,
) -> Result<(), IpcError> {
    daemon_client
        .close_workspace_sessions(&request.workspace_id)
        .await
}

#[cfg(feature = "desktop")]
/// Whether this desktop's daemon can end a workspace's sessions without unregistering it.
#[tauri::command]
pub async fn cmd_project_close_sessions_supported(
    daemon_client: State<'_, Arc<DaemonClient>>,
) -> Result<bool, IpcError> {
    Ok(daemon_client.supports_close_workspace_sessions().await)
}

#[cfg(feature = "desktop")]
/// Publishes the desktop sidebar model; the daemon persists it off the async runtime.
#[tauri::command]
pub async fn cmd_sync_desktop_sidebar(
    daemon_client: State<'_, Arc<DaemonClient>>,
    model: serde_json::Value,
) -> Result<u64, IpcError> {
    daemon_client.sync_desktop_sidebar(model).await
}

#[cfg(feature = "desktop")]
/// Reads one workspace's shared layout document. With `after_revision` the daemon parks until
/// the stored revision is newer, so the desktop's long-poll loop costs one call per change.
/// `worktree_key` selects one worktree bucket of the workspace; absent is the workspace-level
/// document a legacy publisher reads.
#[tauri::command]
pub async fn cmd_layout_get(
    daemon_client: State<'_, Arc<DaemonClient>>,
    workspace_id: String,
    worktree_key: Option<String>,
    after_revision: Option<u64>,
    pending_leaves: Option<Vec<String>>,
) -> Result<crate::remote::machine_protocol::SharedLayout, IpcError> {
    daemon_client
        .layout_get(
            &workspace_id,
            worktree_key.as_deref(),
            after_revision,
            pending_leaves.unwrap_or_default(),
        )
        .await
}

#[cfg(feature = "desktop")]
/// Reads one layout document only if it is the current one; `None` when the daemon predates
/// layouts. An SSH target that does not answer is an error.
#[tauri::command]
pub async fn cmd_layout_get_current(
    daemon_client: State<'_, Arc<DaemonClient>>,
    workspace_id: String,
    worktree_key: Option<String>,
) -> Result<Option<crate::remote::machine_protocol::SharedLayout>, IpcError> {
    daemon_client
        .layout_get_current(&workspace_id, worktree_key.as_deref())
        .await
}

#[cfg(feature = "desktop")]
/// Publishes this desktop's layout. A stale base answers the stored document with
/// `conflict: true` instead of failing, so the caller rebases without a second read.
#[tauri::command]
pub async fn cmd_layout_put(
    daemon_client: State<'_, Arc<DaemonClient>>,
    workspace_id: String,
    worktree_key: Option<String>,
    base_revision: u64,
    tabs: Vec<crate::remote::machine_protocol::SharedTab>,
) -> Result<crate::remote::machine_protocol::LayoutPutOutcome, IpcError> {
    daemon_client
        .layout_put(&workspace_id, worktree_key.as_deref(), base_revision, tabs)
        .await
}

#[cfg(feature = "desktop")]
/// Answers the current document once it is newer than `after_revision`, parking up to the
/// daemon's long-poll timeout. Same bucket selection as `cmd_layout_get`.
#[tauri::command]
pub async fn cmd_layout_wait(
    daemon_client: State<'_, Arc<DaemonClient>>,
    workspace_id: String,
    worktree_key: Option<String>,
    after_revision: u64,
) -> Result<crate::remote::machine_protocol::SharedLayout, IpcError> {
    daemon_client
        .layout_get(
            &workspace_id,
            worktree_key.as_deref(),
            Some(after_revision),
            Vec::new(),
        )
        .await
}

#[cfg(feature = "desktop")]
/// Reads one workspace's view document (worktree order and pane marks); `None` when the daemon
/// predates it. With `after_revision` the daemon parks as it does for a layout.
#[tauri::command]
pub async fn cmd_workspace_view_get(
    daemon_client: State<'_, Arc<DaemonClient>>,
    workspace_id: String,
    after_revision: Option<u64>,
) -> Result<Option<crate::remote::machine_protocol::WorkspaceView>, IpcError> {
    if !daemon_client.supports_workspace_view().await? {
        return Ok(None);
    }
    daemon_client
        .workspace_view_get(&workspace_id, after_revision)
        .await
        .map(Some)
}

#[cfg(feature = "desktop")]
/// Writes worktree order and reads; a stale base answers the stored document with `conflict`.
#[tauri::command]
pub async fn cmd_workspace_view_put(
    daemon_client: State<'_, Arc<DaemonClient>>,
    workspace_id: String,
    base_revision: u64,
    worktree_order: Option<Vec<String>>,
    read: Vec<crate::remote::machine_protocol::PaneMarkRead>,
) -> Result<crate::remote::machine_protocol::WorkspaceViewPutOutcome, IpcError> {
    daemon_client
        .workspace_view_put(&workspace_id, base_revision, worktree_order, read)
        .await
}

/// Lists the local branches and tags a worktree can be based on. Remote-tracking
/// branches are deliberately excluded.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_project_refs(
    registry: State<'_, WorkspaceRegistry>,
    request: ProjectBranchesRequest,
) -> Result<ProjectRefs, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || {
        let manager = registry
            .manager(&request.workspace_id)
            .map_err(IpcError::from)?;
        if !manager.git_backing().map_err(IpcError::from)? {
            return Ok(ProjectRefs::default());
        }
        project_refs(manager.repo_root())
    })
    .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_project_unregister<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    daemon_client: State<'_, Arc<DaemonClient>>,
    workspace_registry: State<'_, WorkspaceRegistry>,
    request: UnregisterProjectRequest,
) -> Result<(), IpcError> {
    // Revoke the daemon binding first: it backs the remote gateway, so a
    // failure must propagate instead of silently leaving a removed project
    // reachable by paired remote devices. Local registry cleanup runs only
    // after the revocation succeeds, keeping both sides consistent.
    daemon_client
        .unregister_workspace(&request.workspace_id)
        .await?;
    if crate::ssh::projects::is_remote(&request.workspace_id) {
        let path = super::ssh::get_ssh_store_path(&app)?;
        run_blocking(move || crate::ssh::projects::unregister(&path, &request.workspace_id))
            .await?;
    } else {
        workspace_registry.unregister(&request.workspace_id);
    }
    Ok(())
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_path_reveal<R: tauri::Runtime>(
    _app: tauri::AppHandle<R>,
    path: String,
    workspace_id: Option<String>,
) -> Result<(), IpcError> {
    crate::ssh::projects::guard_reveal(workspace_id.as_deref())?;
    run_blocking(move || {
        let p = std::path::Path::new(&path);
        if !p.exists() {
            return Err(IpcError::new(
                crate::ipc::error::IpcErrorCode::InvalidPath,
                format!("Path does not exist: {path}"),
            ));
        }

        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("open")
                .arg("-R")
                .arg(&path)
                .spawn()
                .map_err(|err| {
                    IpcError::internal(format!("Failed to reveal path '{path}': {err}"))
                })?;
        }

        #[cfg(target_os = "windows")]
        {
            // Pass one unquoted argument and let Rust's arg escaping own the
            // quoting; manually embedding "" shifts the argument boundary
            // CreateProcess reconstructs and lets paths with quotes inject
            // extra explorer arguments.
            std::process::Command::new("explorer")
                .arg(format!("/select,{path}"))
                .spawn()
                .map_err(|err| {
                    IpcError::internal(format!("Failed to reveal path '{path}': {err}"))
                })?;
        }

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let target = if p.is_dir() {
                p
            } else {
                p.parent().unwrap_or(p)
            };
            std::process::Command::new("xdg-open")
                .arg(target)
                .spawn()
                .map_err(|err| {
                    IpcError::internal(format!("Failed to reveal path '{path}': {err}"))
                })?;
        }

        Ok(())
    })
    .await
}

#[cfg(all(test, feature = "desktop"))]
mod project_refs_tests {
    use super::*;

    #[tokio::test]
    async fn cmd_project_refs_rejects_ssh_workspace_ids() {
        use tauri::Manager;

        let app = tauri::test::mock_builder()
            .manage(WorkspaceRegistry::new())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");

        let error = cmd_project_refs(
            app.state::<WorkspaceRegistry>(),
            ProjectBranchesRequest {
                workspace_id: "ssh:opaque-hash".to_string(),
            },
        )
        .await
        .unwrap_err();

        assert_eq!(error.code, crate::ipc::IpcErrorCode::Unsupported);
    }
}
