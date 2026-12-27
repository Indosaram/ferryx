//! Remote SSH project registration and listing (Tauri-free core of `ipc::project_remote`).

use crate::{operations, projects, runtime};
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_worktree::WorkspaceRegistry;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegisterRemoteProjectRequest {
    pub workspace_id: String,
    pub host_id: String,
    pub repo_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisteredRemoteProject {
    pub workspace_id: String,
    pub repo_root: String,
    pub git_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_remote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_common_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_head: Option<String>,
    pub host_id: String,
    pub host_label: String,
}

/// Validate a saved SSH host and remote directory, then persist their canonical
/// project identity. This is the exact core used by `cmd_project_register_remote`;
/// standalone callers supply an existing `ssh_hosts.json` inventory path and a
/// Tokio runtime, without constructing a Tauri AppHandle. No executable or trust
/// policy is accepted in the request. The desktop command additionally checks
/// local daemon availability before calling this function.
///
/// `workspace_id` is advisory: both an initial local-style slug and a returned
/// `ssh:<hash>` ID are accepted. Callers must adopt the returned canonical ID.
pub async fn register_remote_project(
    host_store: PathBuf,
    request: RegisterRemoteProjectRequest,
) -> Result<RegisteredRemoteProject, IpcError> {
    // The requested slug is advisory, as in local canonical registration. Identity
    // comes from the canonical host/path, not the user-provided display slug.
    if !projects::is_remote(&request.workspace_id) {
        WorkspaceRegistry::validate_workspace_id(&request.workspace_id).map_err(IpcError::from)?;
    }
    let lookup = host_store.clone();
    let host = run_blocking(move || projects::enabled_host(&lookup, &request.host_id)).await?;
    let environment = runtime::detect(&host).await?;
    let probed = operations::probe(&host, &environment, &request.repo_path).await?;
    let project = projects::RemoteProject {
        workspace_id: projects::identity(&host.id, &probed.repo_root),
        host_id: host.id.clone(),
        repo_root: probed.repo_root.clone(),
        git_root: probed.git_root.clone(),
        git_remote: probed.git_remote.clone(),
        git_branch: probed.git_branch.clone(),
        git_head: probed.git_head.clone(),
        platform: Some(environment.platform),
    };
    let probed_host = host.clone();
    let project = run_blocking(move || {
        if projects::enabled_host(&host_store, &project.host_id)? != probed_host {
            return Err(IpcError::new(
                IpcErrorCode::InvalidPath,
                "SSH host changed during registration; validate the project again",
            ));
        }
        projects::persist(&host_store, project)
    })
    .await?;
    Ok(RegisteredRemoteProject {
        workspace_id: project.workspace_id,
        repo_root: project.repo_root,
        git_root: project.git_root,
        git_remote: project.git_remote,
        git_common_dir: probed.git_common_dir,
        git_branch: project.git_branch,
        git_head: project.git_head,
        host_id: project.host_id,
        host_label: host.label,
    })
}

pub async fn list_remote_projects(
    host_store: PathBuf,
) -> Result<Vec<RegisteredRemoteProject>, IpcError> {
    run_blocking(move || {
        let entries = projects::list_enabled_with_hosts(&host_store)?;
        Ok(entries
            .into_iter()
            .map(|(project, host)| RegisteredRemoteProject {
                workspace_id: project.workspace_id,
                repo_root: project.repo_root,
                git_root: project.git_root,
                git_remote: project.git_remote,
                git_common_dir: None,
                git_branch: project.git_branch,
                git_head: project.git_head,
                host_id: project.host_id,
                host_label: host.label,
            })
            .collect())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc_ssh::SshHostStore;
    use crate::{SshAuthMethod, SshHost, SshHostSource};

    #[test]
    fn remote_registration_wire_request_rejects_extra_execution_fields() {
        let request: RegisterRemoteProjectRequest = serde_json::from_value(serde_json::json!({
            "workspaceId": "project", "hostId": "host", "repoPath": "/srv/project"
        }))
        .unwrap();
        assert_eq!(request.repo_path, "/srv/project");
        assert!(
            serde_json::from_value::<RegisterRemoteProjectRequest>(serde_json::json!({
                "workspaceId": "project", "hostId": "host", "repoPath": "/srv/project", "program": "sh"
            }))
            .is_err()
        );
    }

    #[test]
    fn remote_startup_cannot_use_local_shell_resolver() {
        let startup = ferryx_daemon_protocol::protocol::TerminalStartup::RemoteSsh {
            host_store_path: "/private/ssh_hosts.json".into(),
        };
        assert_eq!(
            ferryx_terminal::shell::resolve_startup_command_pure(
                Some("/bin/sh"),
                Some(&startup),
                ferryx_terminal::shell::TargetPlatform::CURRENT,
                |_| true,
                |_| None,
            )
            .unwrap_err(),
            ferryx_terminal::shell::AgentResumeError::RemoteSshRequiresWorkspace
        );
    }

    #[tokio::test]
    async fn list_remote_projects_reads_enabled_projects_from_remote_projects_store() {
        let root = tempfile::tempdir().unwrap();
        let host_store = root.path().join("ssh_hosts.json");
        let enabled_host = SshHost {
            os: None,
            id: "ssh-omarchy".into(),
            label: "Omarchy".into(),
            hostname: "100.91.254.71".into(),
            port: None,
            username: Some("indo".into()),
            identity_file: None,
            jump_host: None,
            source: SshHostSource::Manual,
            auth_method: SshAuthMethod::Agent,
            disabled: Some(false),
            shell: None,
        };
        let second_host = SshHost {
            id: "ssh-disabled".into(),
            ..enabled_host.clone()
        };
        let store = SshHostStore {
            hosts: vec![enabled_host.clone(), second_host.clone()],
            tombstones: Vec::new(),
        };
        std::fs::write(&host_store, serde_json::to_vec(&store).unwrap()).unwrap();
        let kept = projects::RemoteProject {
            workspace_id: projects::identity("ssh-omarchy", "/home/indo/EclipticRD-Rewrite"),
            host_id: "ssh-omarchy".into(),
            repo_root: "/home/indo/EclipticRD-Rewrite".into(),
            git_root: Some("/home/indo/EclipticRD-Rewrite".into()),
            git_remote: Some("git@github.com:org/ecliptic.git".into()),
            git_branch: Some("main".into()),
            git_head: Some("abc".into()),
            platform: Some(runtime::RemotePlatform::Posix),
        };
        let skipped = projects::RemoteProject {
            workspace_id: projects::identity("ssh-disabled", "/home/indo/ignored"),
            host_id: "ssh-disabled".into(),
            repo_root: "/home/indo/ignored".into(),
            git_root: None,
            git_remote: None,
            git_branch: None,
            git_head: None,
            platform: Some(runtime::RemotePlatform::Posix),
        };
        projects::persist(&host_store, kept.clone()).unwrap();
        projects::persist(&host_store, skipped).unwrap();
        let disabled_store = SshHostStore {
            hosts: vec![
                enabled_host,
                SshHost {
                    disabled: Some(true),
                    ..second_host
                },
            ],
            tombstones: Vec::new(),
        };
        std::fs::write(&host_store, serde_json::to_vec(&disabled_store).unwrap()).unwrap();
        projects::invalidate_store_memo(&host_store);

        let listed = list_remote_projects(host_store).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].workspace_id, kept.workspace_id);
        assert_eq!(listed[0].host_id, "ssh-omarchy");
        assert_eq!(listed[0].host_label, "Omarchy");
        assert_eq!(listed[0].repo_root, "/home/indo/EclipticRD-Rewrite");
    }
}
