use super::state::RemoteGatewayState;
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::IpcError;
use crate::ssh::projects::{self, RemoteProject};
use crate::ssh::SshHost;

pub(super) async fn projects(state: &RemoteGatewayState) -> Result<Vec<RemoteProject>, IpcError> {
    Ok(labeled_projects(state)
        .await?
        .into_iter()
        .map(|(project, _)| project)
        .collect())
}

/// Enabled SSH projects paired with their host's sanitized display label.
pub(super) async fn labeled_projects(
    state: &RemoteGatewayState,
) -> Result<Vec<(RemoteProject, Option<String>)>, IpcError> {
    let Some(store) = state.ssh_store_path.read().clone() else {
        return Ok(Vec::new());
    };
    run_blocking(move || {
        Ok(projects::list_enabled_with_hosts(&store)?
            .into_iter()
            .map(|(project, host)| (project, host_label(&host)))
            .collect())
    })
    .await
}

fn host_label(host: &SshHost) -> Option<String> {
    let label = host.label.trim();
    (!label.is_empty() && !label.chars().any(char::is_control)).then(|| label.to_owned())
}

pub(super) fn label(project: &RemoteProject) -> String {
    project
        .repo_root
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
        .unwrap_or("SSH")
        .to_owned()
}
