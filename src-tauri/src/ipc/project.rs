use crate::daemon::DaemonClient;
use crate::ipc::{run_blocking, IpcError};
use crate::worktree::{run_git, WorkspaceRegistry, WorktreeError, WorktreeManager};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(feature = "desktop")]
use tauri::State;

/// Workspace ID that shipped as a hard-coded alias for the startup repository.
/// It is no longer registered. Clients that persisted it migrate by calling
/// [`cmd_project_initial`] on startup and adopting the canonical ID it returns.
pub const LEGACY_DEFAULT_WORKSPACE_ID: &str = "default";

/// Fallback ID for a root whose folder name carries no usable characters.
const FALLBACK_WORKSPACE_ID: &str = "project";

/// Derives the canonical workspace ID for a repository root from its folder
/// name, restricted to characters `WorkspaceRegistry::validate_workspace_id`
/// accepts (no separators, whitespace, control characters, or leading `-`).
pub fn derive_workspace_id(repo_root: &Path) -> String {
    repo_root
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| {
            let slug: String = name
                .chars()
                .map(|ch| {
                    if ch.is_alphanumeric() || ch == '_' || ch == '-' {
                        ch
                    } else {
                        '-'
                    }
                })
                .collect();
            let trimmed = slug.trim_matches('-');
            if trimmed.is_empty() {
                FALLBACK_WORKSPACE_ID.to_string()
            } else {
                trimmed.to_string()
            }
        })
        .unwrap_or_else(|| FALLBACK_WORKSPACE_ID.to_string())
}

/// Registers (idempotently) and returns the single canonical project for the
/// startup repository.
///
/// The ID is derived from the repository root reported by Git, not from the
/// process working directory, so launching from a subdirectory (`src-tauri/`,
/// a worktree checkout, a test harness) still yields one stable project ID.
pub fn initial_project(registry: &WorkspaceRegistry) -> Result<RegisteredProject, IpcError> {
    let cwd = std::env::current_dir().map_err(|error| {
        IpcError::from(WorktreeError::InvalidPath {
            path: PathBuf::from("."),
            reason: format!("the startup working directory is unavailable: {error}"),
        })
    })?;
    initial_project_from_path(registry, &cwd)
}

/// True when `cwd` names the same directory as `exe_dir`, the folder holding
/// the running executable.
///
/// A Windows Start-Menu shortcut starts the process with the executable's own
/// folder as the working directory, so that launch route would otherwise adopt
/// the installation directory as the user's first project. Both sides are
/// canonicalized and compared as text with the separator and case folding
/// [`crate::ssh::worktree`] uses for Windows paths, because the two spellings
/// can differ in separators, trailing separators, and case. The comparison is
/// driven entirely by its arguments, so it is testable without touching the
/// process working directory.
fn cwd_is_executable_directory(cwd: &Path, exe_dir: &Path) -> bool {
    let canonical_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let canonical_exe = std::fs::canonicalize(exe_dir).unwrap_or_else(|_| exe_dir.to_path_buf());
    let folded = |path: &Path| {
        let text = path.to_string_lossy().replace('\\', "/");
        let trimmed = text.trim_end_matches('/').to_string();
        if cfg!(windows) {
            trimmed.to_lowercase()
        } else {
            trimmed
        }
    };
    let folded_exe = folded(&canonical_exe);
    // An empty executable directory means the path carried no folder at all
    // (a bare relative executable name), which must never match a launch root.
    !folded_exe.is_empty() && folded(&canonical_cwd) == folded_exe
}

pub fn initial_project_from_path(
    registry: &WorkspaceRegistry,
    path: &Path,
) -> Result<RegisteredProject, IpcError> {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // A launch route that names no project root - a macOS `.app` or Linux
    // `.desktop` launch reports `/` or the home directory, and a Windows
    // Start-Menu shortcut reports the folder holding `ferryx.exe` - falls back
    // to the home directory instead of registering the installation directory.
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let launched_from_executable_directory = match exe_dir {
        Some(dir) => cwd_is_executable_directory(&canonical, &dir),
        None => false,
    };
    let target = if canonical.parent().is_none() || launched_from_executable_directory {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        if let Some(home_path) = home {
            let canonical_home = std::fs::canonicalize(&home_path).unwrap_or(home_path);
            if canonical_home.parent().is_some() {
                canonical_home
            } else {
                return Err(IpcError::from(WorktreeError::InvalidPath {
                    path: canonical,
                    reason: "filesystem root cannot be registered as a startup workspace"
                        .to_string(),
                }));
            }
        } else {
            return Err(IpcError::from(WorktreeError::InvalidPath {
                path: canonical,
                reason: "filesystem root cannot be registered as a startup workspace".to_string(),
            }));
        }
    } else {
        canonical
    };
    register_canonical_project(registry, &target, None)
}

/// Registers a repository root under exactly one workspace ID.
///
/// Canonical-root uniqueness: a root already registered under some ID resolves
/// to that existing project instead of gaining a second alias, so the registry
/// holds at most one ID per repository root. When `preferred_id` is `None` the
/// ID is derived from the root's folder name.
pub(crate) fn register_canonical_project(
    registry: &WorkspaceRegistry,
    repo_path: &Path,
    preferred_id: Option<&str>,
) -> Result<RegisteredProject, IpcError> {
    if let Some(id) = preferred_id {
        WorkspaceRegistry::validate_workspace_id(id).map_err(IpcError::from)?;
    }
    // `try_new` canonicalizes the root (walking up to the Git top level when
    // the path lives inside a repository) and falls back to the folder itself
    // for plain directories, so the uniqueness check below compares
    // canonical roots.
    let manager = WorktreeManager::try_new(repo_path).map_err(IpcError::from)?;
    let git_root = if manager.is_git_backed() {
        Some(manager.repo_root().to_path_buf())
    } else {
        None
    };
    let repo_root = manager.repo_root().to_path_buf();

    let git_remote = if manager.is_git_backed() {
        crate::worktree::git::git_remote_origin_url(&repo_root)
    } else {
        None
    };
    let git_common_dir = if manager.is_git_backed() {
        crate::worktree::git::git_common_dir(&repo_root)
    } else {
        None
    };

    if let Some((workspace_id, _)) = registry
        .list()
        .into_iter()
        .find(|(_, manager)| manager.repo_root() == repo_root)
    {
        return Ok(RegisteredProject {
            workspace_id,
            repo_root,
            git_root,
            git_remote,
            git_common_dir,
        });
    }

    let requested_id = match preferred_id {
        Some(requested) => requested.to_string(),
        None => derive_workspace_id(&repo_root),
    };
    // Find-or-insert under one registry write lock: two concurrent
    // registrations of the same root must resolve to one workspace ID.
    let workspace_id = registry
        .register_unique_manager(&requested_id, manager)
        .map_err(IpcError::from)?;
    let repo_root = registry.repo_root(&workspace_id).map_err(IpcError::from)?;
    Ok(RegisteredProject {
        workspace_id,
        repo_root,
        git_root,
        git_remote,
        git_common_dir,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegisterProjectRequest {
    pub workspace_id: String,
    pub repo_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisteredProject {
    pub workspace_id: String,
    pub repo_root: PathBuf,
    /// Canonical Git root when the workspace is a Git repository; `None` for
    /// plain-folder (terminal-only) workspaces.
    pub git_root: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_remote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_common_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectBranchesRequest {
    pub workspace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalBranch {
    pub name: String,
    pub is_current: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRefs {
    pub branches: Vec<LocalBranch>,
    pub tags: Vec<String>,
}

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
) -> Result<crate::remote::machine_protocol::SharedLayout, IpcError> {
    daemon_client
        .layout_get(&workspace_id, worktree_key.as_deref(), after_revision)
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
        .layout_get(&workspace_id, worktree_key.as_deref(), Some(after_revision))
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
        if !manager.is_git_backed() {
            return Ok(ProjectRefs::default());
        }
        project_refs(manager.repo_root())
    })
    .await
}

#[cfg(feature = "desktop")]
fn project_refs(repo_root: &Path) -> Result<ProjectRefs, IpcError> {
    // Full refnames avoid the "heads/<name>" / "tags/<name>" disambiguation
    // %(refname:short) emits when a branch and tag share a name. Combining
    // %(HEAD), refs/heads/, and refs/tags/ into one git invocation avoids two
    // extra subprocess spawns per workspace ref refresh.
    let output = run_git(
        repo_root,
        &[
            "for-each-ref",
            "--sort=refname",
            "--format=%(HEAD)%09%(refname)",
            "refs/heads/",
            "refs/tags/",
        ],
    )
    .map_err(IpcError::from)?;
    Ok(parse_project_refs(&output))
}

#[cfg(feature = "desktop")]
fn parse_project_refs(output: &str) -> ProjectRefs {
    let mut branches = Vec::new();
    let mut tags = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.trim_end_matches('\r');
        let Some((head_marker, refname)) = line.split_once('\t') else {
            continue;
        };
        let refname = refname.trim();
        if let Some(name) = refname.strip_prefix("refs/heads/") {
            if !name.is_empty() {
                branches.push(LocalBranch {
                    name: name.to_string(),
                    is_current: head_marker.trim() == "*",
                });
            }
        } else if let Some(name) = refname.strip_prefix("refs/tags/") {
            if !name.is_empty() {
                tags.push(name.to_string());
            }
        }
    }
    branches.sort_by(|left, right| left.name.cmp(&right.name));
    ProjectRefs { branches, tags }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnregisterProjectRequest {
    pub workspace_id: String,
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

    fn repository() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        run_git(directory.path(), &["init", "-b", "main"]).unwrap();
        run_git(
            directory.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        run_git(directory.path(), &["branch", "b1"]).unwrap();
        directory
    }

    fn branch_names(refs: &ProjectRefs) -> Vec<&str> {
        refs.branches
            .iter()
            .map(|branch| branch.name.as_str())
            .collect()
    }

    #[test]
    fn project_refs_lists_local_branches_and_tags_without_remote_branches() {
        let repo = repository();
        run_git(repo.path(), &["tag", "t1"]).unwrap();
        run_git(
            repo.path(),
            &["update-ref", "refs/remotes/origin/r1", "HEAD"],
        )
        .unwrap();

        let refs = project_refs(repo.path()).unwrap();

        assert_eq!(branch_names(&refs), vec!["b1", "main"]);
        assert!(refs
            .branches
            .iter()
            .any(|branch| branch.name == "main" && branch.is_current));
        assert_eq!(refs.tags, vec!["t1".to_string()]);
    }

    #[test]
    fn project_refs_keeps_plain_names_when_a_branch_and_tag_share_a_name() {
        let repo = repository();
        run_git(repo.path(), &["tag", "b1"]).unwrap();
        run_git(repo.path(), &["tag", "main"]).unwrap();

        let refs = project_refs(repo.path()).unwrap();

        assert_eq!(branch_names(&refs), vec!["b1", "main"]);
        assert!(refs
            .branches
            .iter()
            .any(|branch| branch.name == "main" && branch.is_current));
        assert_eq!(refs.tags, vec!["b1".to_string(), "main".to_string()]);
    }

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

    #[test]
    fn project_refs_returns_empty_tags_for_repo_without_tags() {
        let repo = repository();

        let refs = project_refs(repo.path()).unwrap();

        assert_eq!(branch_names(&refs), vec!["b1", "main"]);
        assert!(refs.tags.is_empty());
    }

    #[test]
    fn project_refs_detached_head_marks_no_branch_as_current() {
        let repo = repository();
        run_git(repo.path(), &["checkout", "--detach", "HEAD"]).unwrap();

        let refs = project_refs(repo.path()).unwrap();

        assert_eq!(branch_names(&refs), vec!["b1", "main"]);
        assert!(refs.branches.iter().all(|branch| !branch.is_current));
    }

    #[test]
    fn parse_project_refs_handles_crlf_and_mixed_refs() {
        let raw = " \trefs/heads/zeta\r\n*\trefs/heads/alpha\r\n \trefs/tags/v1.0\r\n \trefs/tags/alpha\r\n";
        let refs = parse_project_refs(raw);

        assert_eq!(
            refs.branches,
            vec![
                LocalBranch {
                    name: "alpha".to_string(),
                    is_current: true,
                },
                LocalBranch {
                    name: "zeta".to_string(),
                    is_current: false,
                },
            ]
        );
        assert_eq!(refs.tags, vec!["v1.0".to_string(), "alpha".to_string()]);
    }
}

#[cfg(test)]
mod git_identity_tests {
    use super::*;

    fn repository() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        run_git(directory.path(), &["init"]).unwrap();
        run_git(
            directory.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        directory
    }

    #[test]
    fn registration_prefers_upstream_identity_over_fork_origin() {
        let directory = repository();
        run_git(
            directory.path(),
            &["remote", "add", "origin", "git@github.com:fork/app.git"],
        )
        .unwrap();
        run_git(
            directory.path(),
            &[
                "remote",
                "add",
                "upstream",
                "https://github.com/team/app.git",
            ],
        )
        .unwrap();
        let project =
            register_canonical_project(&WorkspaceRegistry::new(), directory.path(), None).unwrap();
        assert_eq!(
            project.git_remote.as_deref(),
            Some("https://github.com/team/app.git")
        );
    }

    #[test]
    fn registration_skips_filesystem_remotes_and_selects_named_hosted_remote() {
        let directory = repository();
        run_git(
            directory.path(),
            &["remote", "add", "origin", "../local-bundle"],
        )
        .unwrap();
        run_git(
            directory.path(),
            &[
                "remote",
                "add",
                "zeta",
                "https://git.example.com/team/z.git",
            ],
        )
        .unwrap();
        run_git(
            directory.path(),
            &[
                "remote",
                "add",
                "alpha",
                "https://git.example.com/team/a.git",
            ],
        )
        .unwrap();
        let project =
            register_canonical_project(&WorkspaceRegistry::new(), directory.path(), None).unwrap();
        assert_eq!(
            project.git_remote.as_deref(),
            Some("https://git.example.com/team/a.git")
        );
    }

    #[test]
    fn linked_worktree_registration_keeps_execution_root_and_exposes_common_git_directory() {
        let directory = repository();
        let linked = directory.path().join("feature-checkout");
        run_git(
            directory.path(),
            &["worktree", "add", "-b", "feature", linked.to_str().unwrap()],
        )
        .unwrap();
        let registry = WorkspaceRegistry::new();
        let main = register_canonical_project(&registry, directory.path(), None).unwrap();
        let feature = register_canonical_project(&registry, &linked, None).unwrap();
        let main_wire = serde_json::to_value(&main).unwrap();
        let feature_wire = serde_json::to_value(&feature).unwrap();
        assert_eq!(
            main_wire["gitCommonDir"],
            serde_json::json!(std::fs::canonicalize(directory.path().join(".git")).unwrap())
        );
        assert_eq!(feature_wire["gitCommonDir"], main_wire["gitCommonDir"]);
        assert_ne!(feature.workspace_id, main.workspace_id);
        assert_eq!(feature.repo_root, std::fs::canonicalize(linked).unwrap());
        assert_eq!(feature.git_root.as_ref(), Some(&feature.repo_root));
    }
}

#[cfg(test)]
mod launch_directory_tests {
    use super::*;

    #[test]
    fn executable_directory_is_not_a_project_root() {
        let install = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        // The installation directory is rejected, however it is spelled.
        assert!(cwd_is_executable_directory(install.path(), install.path()));
        assert!(cwd_is_executable_directory(
            &install.path().join("."),
            install.path()
        ));
        // A real project directory is still adopted.
        assert!(!cwd_is_executable_directory(project.path(), install.path()));
    }
}
