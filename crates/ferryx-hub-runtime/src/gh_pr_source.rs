//! Hub `PrSource` adapter over `ferryx_remote_gateway::remote_ipc::github_pr`.

use std::path::PathBuf;

use ferryx_foundation::blocking::run_blocking;
use ferryx_remote_gateway::remote_ipc::github_pr::{
    fetch_pr, is_absent, plan_pr, resolve_gh_program,
};

/// The hub's read-only source of a lane's pull request: the production
/// [`ferryx_hub::lanes::pull_request::PrSource`].
pub struct GhPrSource;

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
