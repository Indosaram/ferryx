//! Desktop Tauri commands for GitHub issue intake and star checks; the pure runner,
//! parsers, and types live in [`ferryx_worktree::github_issue`].

use crate::ipc::error::{IpcError, IpcErrorCode};
use crate::ipc::run_blocking;
use crate::worktree::WorkspaceRegistry;
use ferryx_hub::trackers::{preview_tracker_issue_default, TrackerKind};
pub use ferryx_hub::trackers::{TrackerIssuePreview, TrackerIssuePreviewRequest};
use ferryx_worktree::github_issue::{
    gh_not_found_error, preview_github_issue, probe_star_status, star_repository, GH_PROGRAM,
};
pub use ferryx_worktree::github_issue::{
    GitHubIssuePreview, GitHubIssuePreviewRequest, GitHubStarStatus, GH_MAX_STDERR_BYTES,
    GH_MAX_STDOUT_BYTES, GH_TIMEOUT, ISSUE_BODY_MAX_BYTES,
};
use std::path::PathBuf;
use tauri::State;

/// Resolves `gh` through the shared search path rather than the process PATH
/// alone: a GUI-launched app inherits a minimal PATH on macOS, where a Homebrew
/// or `~/.local/bin` install would be invisible, while the login shell's PATH is
/// what the user's own terminal resolves against.
fn resolve_gh_program() -> Result<PathBuf, IpcError> {
    resolve_gh_in(&crate::ipc::agents::search_paths())
}

/// Resolves `gh` in an explicit search path list, so the lookup stays testable
/// without touching the process environment or spawning a login shell.
fn resolve_gh_in(search_paths: &[PathBuf]) -> Result<PathBuf, IpcError> {
    crate::ipc::agents::resolve_binary(GH_PROGRAM, search_paths).ok_or_else(gh_not_found_error)
}

#[tauri::command]
pub async fn cmd_github_issue_preview(
    registry: State<'_, WorkspaceRegistry>,
    request: GitHubIssuePreviewRequest,
) -> Result<GitHubIssuePreview, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || preview_github_issue(&registry, &request, resolve_gh_program)).await
}

/// Previews one issue from any supported issue tracker provider (GitHub, Linear, GitLab, Jira)
/// for a registered local Git-backed project. Synchronous workspace checks and config reads run
/// strictly via `run_blocking` / `spawn_blocking`.
#[tauri::command]
pub async fn cmd_tracker_issue_preview(
    registry: State<'_, WorkspaceRegistry>,
    request: TrackerIssuePreviewRequest,
) -> Result<TrackerIssuePreview, IpcError> {
    let registry_check = (*registry).clone();
    let workspace_id = request.workspace_id.clone();
    run_blocking(move || {
        let manager = registry_check
            .manager(&workspace_id)
            .map_err(IpcError::from)?;
        if !manager.git_backing().map_err(IpcError::from)? {
            return Err(IpcError::new(
                IpcErrorCode::NotAGitRepository,
                "Reading an issue needs a local Git-backed project.",
            ));
        }
        Ok(())
    })
    .await?;

    match preview_tracker_issue_default(&request).await {
        Ok(preview) => Ok(preview),
        Err(error)
            if request.provider == TrackerKind::GitHub
                && request.connection_id.is_none()
                && error.code == IpcErrorCode::Unsupported =>
        {
            let registry = (*registry).clone();
            let gh_request = GitHubIssuePreviewRequest {
                workspace_id: request.workspace_id,
                issue_ref: request.issue_ref,
            };
            let gh = run_blocking(move || {
                preview_github_issue(&registry, &gh_request, resolve_gh_program)
            })
            .await?;
            Ok(TrackerIssuePreview {
                provider: TrackerKind::GitHub,
                id: gh.number.to_string(),
                key: format!("#{}", gh.number),
                title: gh.title,
                body: gh.body,
                body_truncated: gh.body_truncated,
                url: gh.url,
                state: String::new(),
                labels: Vec::new(),
                assignee: None,
                suggested_branch_slug: gh.suggested_slug,
            })
        }
        Err(error) => Err(error),
    }
}

/// Whether the signed-in `gh` account has starred Ferryx.
#[tauri::command]
pub async fn cmd_github_star_status() -> GitHubStarStatus {
    match run_blocking(|| Ok(probe_star_status(resolve_gh_program))).await {
        Ok(status) => status,
        Err(error) => GitHubStarStatus::unknown(error.message),
    }
}

/// Stars Ferryx for the signed-in `gh` account, on an explicit click only.
#[tauri::command]
pub async fn cmd_github_star_repository() -> Result<(), IpcError> {
    run_blocking(|| star_repository(resolve_gh_program)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauri::Manager;

    #[tokio::test]
    async fn command_rejects_a_project_without_git() {
        let dir = tempfile::tempdir().unwrap();
        let registry = WorkspaceRegistry::new();
        registry.register("plain", dir.path()).unwrap();
        let app = tauri::test::mock_builder()
            .manage(registry)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let error = cmd_github_issue_preview(
            app.state(),
            GitHubIssuePreviewRequest {
                workspace_id: "plain".to_string(),
                issue_ref: "12".to_string(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, IpcErrorCode::NotAGitRepository);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_gh_in_rejects_missing_and_non_executable_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let search: Vec<PathBuf> = vec![dir.path().to_path_buf()];
        assert_eq!(
            resolve_gh_in(&search).unwrap_err().code,
            IpcErrorCode::CliExecutableNotFound
        );
        assert_eq!(
            resolve_gh_in(&[]).unwrap_err().code,
            IpcErrorCode::CliExecutableNotFound
        );
        let plain = dir.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("gh"), "not a program").unwrap();
        assert_eq!(
            resolve_gh_in(&[plain]).unwrap_err().code,
            IpcErrorCode::CliExecutableNotFound
        );
        let gh = dir.path().join("gh");
        std::fs::write(&gh, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(resolve_gh_in(&search).unwrap(), gh);
    }
}
