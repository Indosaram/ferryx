//! Pure local project registration, canonical ID derivation, and Git ref listing
//! (Tauri-free core of `ipc::project`).

use crate::{run_git, WorkspaceRegistry, WorktreeError, WorktreeManager};
use ferryx_foundation::ipc_error::IpcError;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Workspace ID that shipped as a hard-coded alias for the startup repository.
/// It is no longer registered. Clients that persisted it migrate by calling
/// `cmd_project_initial` on startup and adopting the canonical ID it returns.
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
/// canonicalized and compared as text with separator and case folding on Windows,
/// because the two spellings can differ in separators, trailing separators, and
/// case. The comparison is driven entirely by its arguments, so it is testable
/// without touching the process working directory.
pub fn cwd_is_executable_directory(cwd: &Path, exe_dir: &Path) -> bool {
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
        // When launched from a subdirectory of a Git checkout (e.g. `src-tauri/` during
        // `cargo tauri dev` or tests), adopt the checkout's top-level root.
        crate::manager::git_top_level(&canonical).unwrap_or(canonical)
    };
    register_canonical_project(registry, &target, None)
}

/// Registers a repository root under exactly one workspace ID.
///
/// Canonical-root uniqueness: a root already registered under some ID resolves
/// to that existing project instead of gaining a second alias, so the registry
/// holds at most one ID per repository root. When `preferred_id` is `None` the
/// ID is derived from the root's folder name.
pub fn register_canonical_project(
    registry: &WorkspaceRegistry,
    repo_path: &Path,
    preferred_id: Option<&str>,
) -> Result<RegisteredProject, IpcError> {
    if let Some(id) = preferred_id {
        WorkspaceRegistry::validate_workspace_id(id).map_err(IpcError::from)?;
    }
    // `try_new` canonicalizes `repo_path` and pins the workspace to that directory
    // (Git-backed only when `repo_path` itself is a repository root, plain-folder
    // otherwise), so the uniqueness check below compares canonical roots.
    let manager = WorktreeManager::try_new(repo_path).map_err(IpcError::from)?;
    // A folder with a `.git` that Git could not read keeps its root: it is no plain folder.
    let git_backed = manager.git_backing().unwrap_or(true);
    let git_root = if git_backed {
        Some(manager.repo_root().to_path_buf())
    } else {
        None
    };
    let repo_root = manager.repo_root().to_path_buf();

    let git_remote = if git_backed {
        crate::git::git_remote_origin_url(&repo_root)
    } else {
        None
    };
    let git_common_dir = if git_backed {
        crate::git::git_common_dir(&repo_root)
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
    /// Set by a window that repeats what it lists; nobody asked to add the project.
    #[serde(default)]
    pub is_listed: bool,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnregisterProjectRequest {
    pub workspace_id: String,
}

pub fn project_refs(repo_root: &Path) -> Result<ProjectRefs, IpcError> {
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

pub fn parse_project_refs(output: &str) -> ProjectRefs {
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

#[cfg(test)]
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
