//! Desktop Tauri command and hub `PrSource` adapter over the pure `gh pr view` core in
//! `ferryx_remote_gateway::remote_ipc::github_pr`.

#[cfg(feature = "desktop")]
use crate::ipc::error::{IpcError, IpcErrorCode};
#[cfg(any(feature = "desktop", feature = "hub"))]
use crate::ipc::run_blocking;
#[cfg(feature = "desktop")]
use crate::worktree::WorkspaceRegistry;
#[cfg(feature = "hub")]
use std::path::PathBuf;
#[cfg(feature = "desktop")]
use tauri::State;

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
        if !manager.is_git_backed() {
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

/// The hub's read-only source of a lane's pull request: the production
/// [`ferryx_hub::lanes::pull_request::PrSource`].
#[cfg(feature = "hub")]
pub struct GhPrSource;

#[cfg(feature = "hub")]
#[async_trait::async_trait]
impl ferryx_hub::lanes::pull_request::PrSource for GhPrSource {
    async fn read(
        &self,
        target: &ferryx_hub::lanes::pull_request::PrReadTarget,
    ) -> ferryx_hub::Result<Option<ferryx_hub::lanes::pull_request::LanePullRequest>> {
        let directory = PathBuf::from(&target.cwd);
        let branch = ferryx_hub::lanes::pull_request::lane_branch(&target.lane_key);
        let lane_key = target.lane_key.clone();
        let observed = run_blocking(move || {
            let plan = plan_pr(&directory, Some(branch.as_str()))?;
            let program = resolve_gh_program()?;
            fetch_pr(&program, &plan)
        })
        .await;
        let pr = match observed {
            Ok(Some(pr)) => pr,
            Ok(None) => return Ok(None),
            Err(error) if is_absent(&error) => return Ok(None),
            Err(error) => return Err(ferryx_hub::HubError::message(error.to_string())),
        };
        let Ok(pr_number) = i64::try_from(pr.number) else {
            return Err(ferryx_hub::HubError::message(format!(
                "the GitHub CLI reported a pull request number Ferryx cannot store: {}",
                pr.number
            )));
        };
        Ok(Some(ferryx_hub::lanes::pull_request::LanePullRequest {
            lane_key,
            repo: pr.repository,
            pr_number,
            state: pr.state,
            url: pr.url,
            title: pr.title,
            head_branch: pr.head_branch,
            // Stamped by `record` with the read time it is given.
            observed_at: String::new(),
            head_sha: pr.head_sha,
            checks_state: pr.checks_state,
        }))
    }
}
