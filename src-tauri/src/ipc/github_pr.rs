//! Desktop Tauri command and hub `PrSource` re-export over `ferryx_remote_gateway::remote_ipc::github_pr`
//! and `ferryx_hub_runtime::gh_pr_source`.

#[cfg(feature = "desktop")]
use crate::ipc::error::{IpcError, IpcErrorCode};
#[cfg(feature = "desktop")]
use crate::ipc::run_blocking;
#[cfg(feature = "desktop")]
use crate::worktree::WorkspaceRegistry;
#[cfg(feature = "desktop")]
use tauri::State;

#[cfg(feature = "hub")]
pub use ferryx_hub_runtime::gh_pr_source::GhPrSource;
pub use ferryx_remote_gateway::remote_ipc::github_pr::*;

/// The lane's pull request, or None when its branch has none.
///
/// A branch without a PR is an ordinary state (the lane has not opened one yet), not a failure,
/// so it is reported as an absent link rather than an error the UI would have to decode.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_github_pr_view(
    registry: State<'_, WorkspaceRegistry>,
    request: GitHubPrViewRequest,
) -> Result<Option<LanePullRequestView>, IpcError> {
    let registry = (*registry).clone();
    run_blocking(move || {
        let manager = registry
            .manager(&request.workspace_id)
            .map_err(IpcError::from)?;
        if !manager.git_backing().map_err(IpcError::from)? {
            return Err(IpcError::new(
                IpcErrorCode::NotAGitRepository,
                "Reading a pull request needs a local Git-backed project.",
            ));
        }
        // Resolve and validate everything before spawning anything: an unusable branch or a
        // non-GitHub origin never reaches `gh`.
        let target = plan_pr(manager.repo_root(), request.branch.as_deref())?;
        let program = resolve_gh_program()?;
        fetch_pr(&program, &target)
    })
    .await
}
