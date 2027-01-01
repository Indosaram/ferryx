use super::*;
use crate::ipc::*;
use crate::worktree::{WorkspaceRegistry, WorktreeIdentity};
use tauri::Manager;

#[tokio::test]
async fn all_local_git_boundaries_reject_remote_namespace_even_without_loaded_metadata() {
    let app = tauri::test::mock_builder()
        .manage(WorkspaceRegistry::new())
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .unwrap();
    let id = "ssh:stored-remote-identity".to_string();
    let worktree = WorktreeIdentity {
        ws_id: "ws".into(),
        slug: "feature".into(),
    };
    let listed = cmd_worktree_list(app.handle().clone(), app.state(), id.clone())
        .await
        .unwrap_err();
    assert_eq!(
        listed.code,
        IpcErrorCode::WorkspaceNotFound,
        "{}",
        listed.message
    );
    assert_eq!(
        cmd_project_refs(
            app.state(),
            ProjectBranchesRequest {
                workspace_id: id.clone()
            }
        )
        .await
        .unwrap_err()
        .code,
        IpcErrorCode::Unsupported
    );
    assert_eq!(
        cmd_worktree_create(
            app.handle().clone(),
            app.state(),
            CreateWorktreeRequest {
                workspace_id: id.clone(),
                worktree: worktree.clone(),
                base_ref: None,
            }
        )
        .await
        .unwrap_err()
        .code,
        IpcErrorCode::Unsupported
    );
    assert_eq!(
        cmd_worktree_delete(
            app.handle().clone(),
            app.state(),
            DeleteWorktreeRequest {
                workspace_id: id.clone(),
                worktree: worktree.clone(),
                delete_branch: Some(true),
            }
        )
        .await
        .unwrap_err()
        .code,
        IpcErrorCode::Unsupported
    );
    assert_eq!(
        cmd_worktree_delete_destructive(
            app.handle().clone(),
            app.state(),
            DeleteWorktreeRequest {
                workspace_id: id.clone(),
                worktree: worktree.clone(),
                delete_branch: Some(true),
            }
        )
        .await
        .unwrap_err()
        .code,
        IpcErrorCode::Unsupported
    );
    assert_eq!(
        cmd_worktree_status(
            app.handle().clone(),
            app.state(),
            WorktreeStatusRequest {
                workspace_id: id.clone(),
                worktree: worktree.clone(),
            }
        )
        .await
        .unwrap_err()
        .code,
        IpcErrorCode::Unsupported
    );
    assert_eq!(
        cmd_worktree_delete_preview(
            app.state(),
            WorktreeStatusRequest {
                workspace_id: id.clone(),
                worktree,
            }
        )
        .await
        .unwrap_err()
        .code,
        IpcErrorCode::Unsupported
    );
    assert_eq!(
        cmd_path_reveal(app.handle().clone(), "/".into(), Some(id.clone()))
            .await
            .unwrap_err()
            .code,
        IpcErrorCode::Unsupported
    );
}

#[tokio::test]
async fn local_registration_never_canonicalizes_a_remote_id_into_a_local_project() {
    let root = tempfile::tempdir().unwrap();
    let registry = WorkspaceRegistry::new();
    registry.register("local-project", root.path()).unwrap();
    let app = tauri::test::mock_builder()
        .manage(registry.clone())
        .manage(Arc::new(DaemonClient::new_with_socket(
            root.path().join("unused.sock"),
        )))
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .unwrap();
    let error = cmd_project_register(
        app.state(),
        app.state(),
        RegisterProjectRequest {
            workspace_id: "ssh:remote".into(),
            repo_path: root.path().to_path_buf(),
            is_listed: false,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, IpcErrorCode::Unsupported);
    assert_eq!(registry.list().len(), 1);
}
