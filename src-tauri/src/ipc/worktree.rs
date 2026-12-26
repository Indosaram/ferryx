#[cfg(feature = "desktop")]
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
#[cfg(feature = "desktop")]
use crate::daemon::DaemonClient;
#[cfg(feature = "desktop")]
use crate::ipc::{run_blocking, IpcError, IpcErrorCode};
#[cfg(test)]
use crate::remote::companion_state::CompanionStateStore;
#[cfg(feature = "desktop")]
use crate::worktree::hydrate::ExternalWorktreeConfigInspection;
#[cfg(any(feature = "desktop", test))]
use crate::worktree::WorkspaceRegistry;
#[cfg(feature = "desktop")]
use crate::worktree::{
    BranchDeletionPreview, DirtyState, ExternalWorktree, Worktree, WorktreeIdentity,
};
#[cfg(any(feature = "desktop", test))]
use std::sync::Arc;
#[cfg(feature = "desktop")]
use tauri::{AppHandle, Emitter, Manager, Runtime, State};

#[cfg(test)]
use ferryx_remote_gateway::remote_ipc::worktree::write_target_id;
pub use ferryx_remote_gateway::remote_ipc::worktree::{
    commit_for_remote, push_for_remote, remote_worktree_path, RemoteCommitRequest,
    RemotePushRequest, COMMIT_STAGE_ALL_CAPABILITY,
};
pub use ferryx_worktree::change_events::{
    WorktreeChangeKind, WorktreeChangedPayload, GIT_BRANCH_MOVED, GIT_HEAD_MOVED,
    WORKTREE_CHANGED_EVENT,
};
pub use ferryx_worktree::ipc_worktree::{
    detect_external_worktree_configs, worktree_response, worktree_settings_get,
    worktree_settings_set, CreateWorktreeRequest, DeleteWorktreeRequest, WorktreeSettingsResponse,
    WorktreeSettingsSetRequest, WorktreeStatusRequest,
};

#[cfg(feature = "desktop")]
pub(crate) fn register_desktop_emitter<R: Runtime>(app: AppHandle<R>) {
    ferryx_worktree::change_events::register_worktree_change_emitter(Arc::new(
        move |workspace_id, worktree, kind| {
            emit_worktree_changed(&app, workspace_id, worktree, kind)
        },
    ));
}

#[cfg(feature = "desktop")]
pub(crate) fn emit_worktree_changed<R: Runtime>(
    app: &AppHandle<R>,
    workspace_id: String,
    worktree: WorktreeIdentity,
    kind: WorktreeChangeKind,
) -> Result<(), IpcError> {
    app.emit(
        WORKTREE_CHANGED_EVENT,
        WorktreeChangedPayload {
            workspace_id,
            worktree: Some(worktree),
            kind,
        },
    )
    .map_err(|error| IpcError::internal(format!("failed to emit worktree_changed: {error}")))
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_list<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    workspace_id: String,
) -> Result<Vec<Worktree>, IpcError> {
    if crate::ssh::projects::is_remote(&workspace_id) {
        let store = crate::ipc::ssh::get_ssh_store_path(&app)?;
        let id = workspace_id.clone();
        let (project, host) =
            run_blocking(move || crate::ssh::projects::resolve(&store, &id)).await?;
        let environment = crate::ssh::runtime::detect_for(&host, project.platform).await?;
        let remote_worktrees =
            crate::ssh::worktree::list_remote(&host, &environment, &project.repo_root)
                .await
                .inspect_err(|err| {
                    if err.code == IpcErrorCode::IoError {
                        crate::ssh::runtime::invalidate(&host);
                    }
                })?;
        let worktrees = remote_worktrees
            .into_iter()
            .map(|wt| Worktree {
                path: std::path::PathBuf::from(wt.path),
                head: wt.head.unwrap_or_default(),
                branch: wt.branch,
                bare: wt.bare,
                detached: wt.detached,
                locked: None,
                prunable: None,
            })
            .collect();
        return Ok(worktrees);
    }
    if workspace_id.starts_with("daemon:") {
        return Ok(Vec::new());
    }

    let registry = (*registry).clone();
    run_blocking(move || {
        ferryx_worktree::ipc_worktree::list_local_worktrees(&registry, &workspace_id)
    })
    .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_settings_get(
    registry: State<'_, WorkspaceRegistry>,
    workspace_id: String,
) -> Result<WorktreeSettingsResponse, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || worktree_settings_get(&registry, &workspace_id)).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_settings_set(
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreeSettingsSetRequest,
) -> Result<WorktreeSettingsResponse, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || worktree_settings_set(&registry, &request)).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_detect_external_worktree_configs(
    repo_path: String,
) -> Result<ExternalWorktreeConfigInspection, IpcError> {
    run_blocking(move || detect_external_worktree_configs(&repo_path)).await
}

#[cfg(feature = "desktop")]
/// Lists the registered local repository's worktrees that Git knows about but that live outside
/// the project folder (for example Orca's). The UI asks before importing any of them; remote and
/// paired projects have no local Git state to inspect and report none.
#[tauri::command]
pub async fn cmd_worktree_list_external(
    registry: State<'_, WorkspaceRegistry>,
    workspace_id: String,
) -> Result<Vec<ExternalWorktree>, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || {
        ferryx_worktree::ipc_worktree::list_external_worktrees(&registry, &workspace_id)
    })
    .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_create<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: CreateWorktreeRequest,
) -> Result<Worktree, IpcError> {
    let registry = (*registry).clone();
    let workspace_id = request.workspace_id.clone();
    let identity = request.worktree.clone();
    let event_workspace_id = workspace_id.clone();
    let event_identity = identity.clone();

    WorkspaceRegistry::validate_workspace_id(&workspace_id).map_err(IpcError::from)?;
    let created = match worktree_response(
        app.state::<Arc<DaemonClient>>()
            .send_request(DaemonRequest::CreateWorktree {
                workspace_id,
                worktree: identity,
                base_ref: request.base_ref,
            })
            .await?,
    )? {
        DaemonResponse::CreateWorktreeOk { worktree } => worktree,
        _ => return Err(IpcError::internal("Unexpected worktree response")),
    };
    registry.bump_revision();

    emit_worktree_changed(
        &app,
        event_workspace_id,
        event_identity,
        WorktreeChangeKind::Created,
    )?;
    Ok(created)
}

#[cfg(feature = "desktop")]
async fn delete_worktree<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: DeleteWorktreeRequest,
    destructive: bool,
) -> Result<(), IpcError> {
    let registry = (*registry).clone();
    let workspace_id = request.workspace_id.clone();
    let identity = request.worktree.clone();
    let delete_branch = request.delete_branch.unwrap_or(false);
    let event_workspace_id = workspace_id.clone();
    let event_identity = identity.clone();

    WorkspaceRegistry::validate_workspace_id(&workspace_id).map_err(IpcError::from)?;
    // Capture both the raw managed path and its canonical form before the daemon removes the
    // checkout/record, since `DIRTY_SNAPSHOTS` keys on the canonical path when the checkout exists.
    // Resolution stats every managed dir and reads worktree settings, so both run on the blocking
    // pool: no synchronous filesystem or settings I/O on an async thread.
    let (deleted_path, canonical_deleted_path) = {
        let registry = registry.clone();
        let workspace_id = workspace_id.clone();
        let identity = identity.clone();
        run_blocking(move || {
            let deleted_path = registry
                .manager(&workspace_id)
                .map_err(IpcError::from)?
                .worktree_path_for(&identity.ws_id, &identity.slug)
                .map_err(IpcError::from)?;
            let canonical_deleted_path = std::fs::canonicalize(&deleted_path).ok();
            Ok((deleted_path, canonical_deleted_path))
        })
        .await?
    };
    let pruned = match worktree_response(
        app.state::<Arc<DaemonClient>>()
            .send_request(DaemonRequest::DeleteWorktree {
                workspace_id,
                worktree: identity,
                delete_branch,
                destructive,
            })
            .await?,
    )? {
        DaemonResponse::DeleteWorktreeOk { pruned } => pruned,
        _ => return Err(IpcError::internal("Unexpected worktree response")),
    };
    registry.bump_revision();
    ferryx_worktree::ipc_worktree::clear_dirty_snapshot(&deleted_path);
    if let Some(ref canonical_path) = canonical_deleted_path {
        ferryx_worktree::ipc_worktree::clear_dirty_snapshot(canonical_path);
    }

    // The disk-scan cache is optional app state: a host that never managed it
    // (a test harness, or a future embedder) must still be able to delete a
    // worktree. `state()` panics when unmanaged, so ask for it fallibly the way
    // every other optional-state call site in this crate does.
    if let Some(scans) = app.try_state::<crate::ipc::worktree_disk::WorktreeDiskScans>() {
        if let Some(snapshot) = scans.remove_deleted(&event_workspace_id, &deleted_path) {
            let _ = app.emit(
                crate::ipc::worktree_disk::WORKTREE_DISK_SCAN_PROGRESS_EVENT,
                snapshot,
            );
        }
    }

    emit_worktree_changed(
        &app,
        event_workspace_id.clone(),
        event_identity.clone(),
        if destructive {
            WorktreeChangeKind::DestructivelyDeleted
        } else {
            WorktreeChangeKind::Deleted
        },
    )?;
    if pruned {
        emit_worktree_changed(
            &app,
            event_workspace_id,
            event_identity,
            WorktreeChangeKind::Pruned,
        )?;
    }
    Ok(())
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_delete<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: DeleteWorktreeRequest,
) -> Result<(), IpcError> {
    delete_worktree(app, registry, request, false).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_delete_destructive<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: DeleteWorktreeRequest,
) -> Result<(), IpcError> {
    delete_worktree(app, registry, request, true).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_delete_preview(
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreeStatusRequest,
) -> Result<BranchDeletionPreview, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || ferryx_worktree::ipc_worktree::delete_preview(&registry, &request)).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_worktree_status<R: Runtime>(
    app: AppHandle<R>,
    registry: State<'_, WorkspaceRegistry>,
    request: WorktreeStatusRequest,
) -> Result<DirtyState, IpcError> {
    let registry = (*registry).clone();
    let workspace_id = request.workspace_id.clone();
    let identity = request.worktree.clone();
    let event_workspace_id = workspace_id.clone();
    let event_identity = identity.clone();

    let (status, changed) = run_blocking(move || {
        ferryx_worktree::ipc_worktree::worktree_status_with_snapshot(
            &registry,
            &workspace_id,
            &identity,
        )
    })
    .await?;

    if changed {
        emit_worktree_changed(
            &app,
            event_workspace_id,
            event_identity,
            WorktreeChangeKind::DirtyChanged,
        )?;
    }
    Ok(status)
}

#[cfg(test)]
mod remote_write_contract_tests {
    use super::*;

    #[test]
    fn remote_write_requests_require_the_fence_and_never_take_a_path() {
        assert!(serde_json::from_value::<RemoteCommitRequest>(
            serde_json::json!({ "requestId": "r", "message": "m", "expectedBranch": "main" })
        )
        .is_err());
        assert!(serde_json::from_value::<RemotePushRequest>(
            serde_json::json!({ "requestId": "r", "expectedHead": "h", "expectedBranch": "b", "worktreePath": "/x" })
        )
        .is_err());
    }

    #[test]
    fn write_target_ids_name_the_workspace_and_slug_only() {
        assert_eq!(write_target_id("ws", Some("feat")), "ws/ws/feat");
        assert_eq!(write_target_id("ws", None), "ws/ws");
    }
}

#[cfg(test)]
mod remote_git_write_tests {
    use super::*;
    use crate::worktree::{run_git, CreateWorktreeOptions};

    struct Fixture {
        dir: tempfile::TempDir,
        registry: WorkspaceRegistry,
        store: Arc<CompanionStateStore>,
        worktree: std::path::PathBuf,
        branch: String,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]).unwrap();
        run_git(&repo, &["config", "user.name", "Remote write fixture"]).unwrap();
        run_git(&repo, &["config", "user.email", "fixture@example.invalid"]).unwrap();
        run_git(&repo, &["config", "commit.gpgsign", "false"]).unwrap();
        std::fs::write(repo.join("a.txt"), "base\n").unwrap();
        run_git(&repo, &["add", "a.txt"]).unwrap();
        run_git(&repo, &["commit", "-q", "-m", "base"]).unwrap();
        run_git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", "remote.git"],
        )
        .unwrap();
        let bare = dir.path().join("remote.git");
        run_git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        let registry = WorkspaceRegistry::new();
        registry.register("ws1", &repo).unwrap();
        let manager = registry.manager("ws1").unwrap();
        let path = manager.worktree_path_for("ws1", "feat").unwrap();
        let worktree = manager
            .create_worktree(CreateWorktreeOptions::new("ws1", "feat", &path))
            .unwrap()
            .path;
        let branch = run_git(&worktree, &["symbolic-ref", "--short", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        let store = Arc::new(
            CompanionStateStore::open(dir.path().join("state").join("team-machine-state.v1.json"))
                .unwrap(),
        );
        Fixture {
            dir,
            registry,
            store,
            worktree,
            branch,
        }
    }

    fn head(path: &std::path::Path) -> String {
        run_git(path, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string()
    }

    #[tokio::test]
    async fn remote_commit_and_push_are_idempotent_by_request_id_and_fenced_by_head() {
        let fx = fixture();
        let base = head(&fx.worktree);
        std::fs::write(fx.worktree.join("a.txt"), "base\nremote\n").unwrap();
        run_git(&fx.worktree, &["add", "a.txt"]).unwrap();
        let commit = || RemoteCommitRequest {
            request_id: "remote-commit-1".into(),
            expected_head: base.clone(),
            expected_branch: fx.branch.clone(),
            message: "from the phone".into(),
            attribute_session_id: Some("backend-session-1".into()),
            stage_all: false,
        };
        let run_commit = |request: RemoteCommitRequest| {
            commit_for_remote(
                fx.registry.clone(),
                Arc::clone(&fx.store),
                "ws1".into(),
                Some("feat".into()),
                request,
            )
        };
        let first = run_commit(commit()).await.unwrap();
        let second = run_commit(commit()).await.unwrap();
        assert_eq!(first, second);
        assert_eq!(
            first.status,
            crate::remote::machine_protocol::GitWriteStatus::Applied
        );
        assert_eq!(first.repo_id, "ws1/ws1/feat");
        assert_eq!(
            first.resulting_head.as_deref(),
            Some(head(&fx.worktree).as_str())
        );
        assert_eq!(
            run_git(&fx.worktree, &["rev-list", "--count", "HEAD"])
                .unwrap()
                .trim(),
            "2"
        );
        let body = run_git(&fx.worktree, &["log", "-1", "--format=%B"]).unwrap();
        assert!(body.contains("Ferryx-Attribution: "), "{body}");
        assert!(
            !body.contains("backend-session-1"),
            "the session id never reaches the commit: {body}"
        );

        // A stale head is refused before anything is written.
        std::fs::write(fx.worktree.join("b.txt"), "b\n").unwrap();
        run_git(&fx.worktree, &["add", "b.txt"]).unwrap();
        let stale = RemoteCommitRequest {
            request_id: "remote-commit-2".into(),
            ..commit()
        };
        let refused = run_commit(stale).await.unwrap_err();
        assert_eq!(
            serde_json::to_value(&refused.code).unwrap(),
            "GIT_HEAD_MOVED"
        );
        assert_eq!(
            run_git(&fx.worktree, &["rev-list", "--count", "HEAD"])
                .unwrap()
                .trim(),
            "2"
        );

        let pushed_head = head(&fx.worktree);
        let push = || RemotePushRequest {
            request_id: "remote-push-1".into(),
            expected_head: pushed_head.clone(),
            expected_branch: fx.branch.clone(),
            remote: None,
        };
        let run_push = |request: RemotePushRequest| {
            push_for_remote(
                fx.registry.clone(),
                Arc::clone(&fx.store),
                "ws1".into(),
                Some("feat".into()),
                request,
            )
        };
        let pushed = run_push(push()).await.unwrap();
        assert_eq!(run_push(push()).await.unwrap(), pushed);
        let bare = fx.dir.path().join("remote.git");
        let remote_head = format!("refs/heads/{}", fx.branch);
        assert_eq!(
            run_git(&bare, &["rev-parse", remote_head.as_str()])
                .unwrap()
                .trim(),
            pushed_head
        );
        assert!(run_git(&bare, &["for-each-ref", "refs/notes"])
            .unwrap()
            .trim()
            .is_empty());

        // An unknown worktree slug is refused; a path never addresses a remote write.
        let missing = push_for_remote(
            fx.registry.clone(),
            Arc::clone(&fx.store),
            "ws1".into(),
            Some("nope".into()),
            RemotePushRequest {
                request_id: "remote-push-2".into(),
                ..push()
            },
        )
        .await;
        assert!(missing.is_err(), "{missing:?}");
    }

    #[tokio::test]
    async fn a_write_without_a_slug_commits_and_pushes_the_workspace_root_checkout() {
        let fx = fixture();
        let root = fx.registry.repo_root("ws1").unwrap();
        let base = head(&root);
        let worktree_head = head(&fx.worktree);
        std::fs::write(root.join("a.txt"), "base\nroot\n").unwrap();
        let committed = commit_for_remote(
            fx.registry.clone(),
            Arc::clone(&fx.store),
            "ws1".into(),
            None,
            RemoteCommitRequest {
                request_id: "root-commit-1".into(),
                expected_head: base.clone(),
                expected_branch: "main".into(),
                message: "from the phone on main".into(),
                attribute_session_id: None,
                stage_all: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(committed.repo_id, "ws1/ws1");
        let root_head = head(&root);
        assert_ne!(root_head, base);
        assert_eq!(
            committed.resulting_head.as_deref(),
            Some(root_head.as_str())
        );
        assert_eq!(head(&fx.worktree), worktree_head);
        let tracked = run_git(&root, &["ls-tree", "-r", "--name-only", "HEAD"]).unwrap();
        assert_eq!(tracked.trim(), "a.txt");

        let pushed = push_for_remote(
            fx.registry.clone(),
            Arc::clone(&fx.store),
            "ws1".into(),
            None,
            RemotePushRequest {
                request_id: "root-push-1".into(),
                expected_head: root_head.clone(),
                expected_branch: "main".into(),
                remote: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(pushed.repo_id, "ws1/ws1");
        let bare = fx.dir.path().join("remote.git");
        assert_eq!(
            run_git(&bare, &["rev-parse", "refs/heads/main"])
                .unwrap()
                .trim(),
            root_head
        );
    }
}

#[cfg(all(test, unix, feature = "desktop"))]
mod deletion_repair_tests {
    use super::*;
    use crate::ipc::worktree_disk::WorktreeDiskScans;
    use crate::worktree::{run_git, CreateWorktreeOptions};
    use tauri::{Listener, Manager};

    // Copy existing objects; never create commits or mutate the source repository.
    fn fixture() -> (
        tempfile::TempDir,
        WorkspaceRegistry,
        WorktreeIdentity,
        Worktree,
    ) {
        let target_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let dir = std::env::var("TMPDIR")
            .ok()
            .and_then(|t| tempfile::tempdir_in(t).ok())
            .or_else(|| tempfile::tempdir_in(&target_dir).ok())
            .unwrap_or_else(|| tempfile::tempdir().unwrap());
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init", "--quiet"]).unwrap();
        run_git(&repo, &["config", "user.name", "Deletion fixture"]).unwrap();
        run_git(&repo, &["config", "user.email", "fixture@example.invalid"]).unwrap();
        run_git(&repo, &["commit", "--allow-empty", "-m", "base"]).unwrap();
        std::fs::write(repo.join("target.txt"), b"unmerged change").unwrap();
        run_git(&repo, &["add", "target.txt"]).unwrap();
        run_git(&repo, &["commit", "-m", "target"]).unwrap();
        let tip = run_git(&repo, &["rev-parse", "HEAD"]).unwrap();
        run_git(&repo, &["checkout", "--detach", "HEAD~1"]).unwrap();
        let registry = WorkspaceRegistry::new();
        registry.register("repair", &repo).unwrap();
        let manager = registry.manager("repair").unwrap();
        let identity = WorktreeIdentity {
            ws_id: "repair".into(),
            slug: "target".into(),
        };
        let path = manager
            .worktree_path_for(&identity.ws_id, &identity.slug)
            .unwrap();
        let wt = manager
            .create_worktree(
                CreateWorktreeOptions::new("repair", "target", path).with_base_ref(tip.trim()),
            )
            .unwrap();
        (dir, registry, identity, wt)
    }

    async fn deletion_daemon(
        root: &std::path::Path,
        registry: &WorkspaceRegistry,
    ) -> (
        Arc<DaemonClient>,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let owner = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.join("config.json")),
            Some(root.join("auth.json")),
        ));
        owner
            .remote_state()
            .machine_services
            .as_ref()
            .unwrap()
            .workspaces
            .register(
                "repair",
                registry
                    .manager("repair")
                    .unwrap()
                    .repo_root()
                    .to_str()
                    .unwrap(),
            )
            .unwrap();
        let socket = root.join("repair.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut clients = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    accepted = listener.accept() => {
                        let (stream, _) = accepted.unwrap();
                        clients.spawn(owner.clone().handle_client(stream));
                    }
                }
            }
            clients.shutdown().await;
        });
        (Arc::new(DaemonClient::new_with_socket(socket)), stop, task)
    }

    async fn stop_deletion_daemon(
        stop: tokio::sync::oneshot::Sender<()>,
        mut task: tokio::task::JoinHandle<()>,
    ) {
        stop.send(()).unwrap();
        match tokio::time::timeout(std::time::Duration::from_secs(10), &mut task).await {
            Ok(result) => result.unwrap(),
            Err(_) => {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
                panic!("deletion daemon failed to stop");
            }
        }
    }

    #[tokio::test]
    async fn deletion_repair_preview_reports_current_dirty_and_unmerged_loss() {
        let (_dir, registry, identity, wt) = fixture();
        let app = tauri::test::mock_builder()
            .manage(registry)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let request = WorktreeStatusRequest {
            workspace_id: "repair".into(),
            worktree: identity,
        };
        let clean = cmd_worktree_delete_preview(app.state(), request.clone())
            .await
            .unwrap();
        assert!(!clean.merged);
        let clean = serde_json::to_value(clean).unwrap();
        assert_eq!(
            clean["dirtyState"]["isDirty"], false,
            "preview must include current dirty state"
        );
        assert_eq!(clean["missing"], false);
        std::fs::write(wt.path.join("repair-untracked.txt"), b"current loss").unwrap();
        let dirty = serde_json::to_value(
            cmd_worktree_delete_preview(app.state(), request)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(dirty["merged"], false);
        assert_eq!(dirty["dirtyState"]["isDirty"], true);
        assert_eq!(
            dirty["dirtyState"]["files"],
            serde_json::json!([{ "statusCode": "??", "path": "repair-untracked.txt" }])
        );
    }

    #[tokio::test]
    async fn deletion_repair_missing_record_preview_and_targeted_cleanup() {
        let (_dir, registry, identity, wt) = fixture();
        let manager = registry.manager("repair").unwrap();
        let other = manager.worktree_path_for("repair", "other").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("repair", "other", &other))
            .unwrap();
        let outside = manager.repo_root().parent().unwrap().join("outside");
        run_git(
            manager.repo_root(),
            &[
                "worktree",
                "add",
                "--detach",
                outside.to_str().unwrap(),
                "HEAD",
            ],
        )
        .unwrap();
        for path in [&wt.path, &other, &outside] {
            std::fs::remove_dir_all(path).unwrap();
        }
        let (client, stop, daemon) = deletion_daemon(_dir.path(), &registry).await;
        let app = tauri::test::mock_builder()
            .manage(client)
            .manage(registry)
            .manage(WorktreeDiskScans::default())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let preview = cmd_worktree_delete_preview(
            app.state(),
            WorktreeStatusRequest {
                workspace_id: "repair".into(),
                worktree: identity.clone(),
            },
        )
        .await;
        assert!(
            preview.is_ok(),
            "missing managed Git record must resolve for preview: {preview:?}"
        );
        assert_eq!(
            serde_json::to_value(preview.unwrap()).unwrap()["missing"],
            true
        );
        cmd_worktree_delete_destructive(
            app.handle().clone(),
            app.state(),
            DeleteWorktreeRequest {
                workspace_id: "repair".into(),
                worktree: identity,
                delete_branch: Some(true),
            },
        )
        .await
        .unwrap();
        let records = crate::worktree::git_worktree_list(manager.repo_root()).unwrap();
        assert!(!records.iter().any(|r| r.path == wt.path));
        assert!(records.iter().any(|r| r.path == other));
        assert!(records.iter().any(|r| r.path == outside));
        assert!(manager.canonical_allowed_path(&outside).is_err());
        assert!(manager
            .find_worktree_by_slug("repair", "other")
            .unwrap()
            .is_none());
        stop_deletion_daemon(stop, daemon).await;
    }

    #[tokio::test]
    async fn deletion_repair_success_removes_cached_row_and_blocks_stale_worker() {
        let (_dir, registry, identity, wt) = fixture();
        let scans = WorktreeDiskScans::default();
        let row = crate::worktree::disk::WorktreeDiskRow {
            worktree: wt.clone(),
            size_bytes: Some(1),
            last_commit_at: None,
            is_dirty: Some(false),
            dirty_files: vec![],
            error: None,
        };
        let (initial, _) = scans.begin("repair", false);
        scans.finish("repair", &initial.scan_id, Ok(vec![row.clone()]));
        let (worker, _) = scans.begin("repair", true);
        let (client, stop, daemon) = deletion_daemon(_dir.path(), &registry).await;
        let app = tauri::test::mock_builder()
            .manage(client)
            .manage(registry)
            .manage(scans.clone())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (scan_event_tx, mut scan_event_rx) = tokio::sync::mpsc::unbounded_channel();
        app.listen(
            crate::ipc::worktree_disk::WORKTREE_DISK_SCAN_PROGRESS_EVENT,
            move |event: tauri::Event| {
                let snapshot: crate::ipc::worktree_disk::DiskScanSnapshot =
                    serde_json::from_str(event.payload()).unwrap();
                scan_event_tx.send(snapshot).unwrap();
            },
        );
        cmd_worktree_delete_destructive(
            app.handle().clone(),
            app.state(),
            DeleteWorktreeRequest {
                workspace_id: "repair".into(),
                worktree: identity,
                delete_branch: Some(true),
            },
        )
        .await
        .unwrap();
        let cancelled_event =
            tokio::time::timeout(std::time::Duration::from_secs(5), scan_event_rx.recv())
                .await
                .expect("delete must emit scan cancellation event")
                .expect("event received");
        assert_eq!(
            cancelled_event.status,
            crate::ipc::worktree_disk::DiskScanStatus::Cancelled
        );
        assert_eq!(cancelled_event.scan_id, worker.scan_id);
        assert!(!wt.path.exists());
        assert!(
            scans
                .finish("repair", &worker.scan_id, Ok(vec![row]))
                .is_none(),
            "pre-delete worker must not resurrect deleted row"
        );
        assert!(scans.result("repair").unwrap().rows.is_empty());
        let (cached, _) = scans.begin("repair", false);
        assert!(cached.rows.is_empty(), "reopen must not return deleted row");
        stop_deletion_daemon(stop, daemon).await;
    }
}
