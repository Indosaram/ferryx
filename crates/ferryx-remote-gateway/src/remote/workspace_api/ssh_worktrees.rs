use super::*;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_ssh::{ipc_ssh, worktree::RemoteWorktree};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SshWorktreeTarget {
    workspace_id: String,
    ws_id: String,
    slug: String,
    #[serde(default)]
    destructive: bool,
}

/// The one checkout of the host's own listing on this managed branch. The caller never names a path.
async fn listed_path(store: PathBuf, target: &SshWorktreeTarget) -> Result<String, String> {
    let rows = ipc_ssh::list_remote_worktrees(store, target.workspace_id.clone())
        .await
        .map_err(|cause| refusal(cause, "MACHINE_SERVICE_UNAVAILABLE"))?;
    let (ws_id, slug) = (target.ws_id.clone(), target.slug.clone());
    ferryx_foundation::blocking::run_blocking(move || Ok(managed_path(rows, &ws_id, &slug)))
        .await
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_owned())?
        .ok_or_else(|| "WORKTREE_NOT_FOUND".to_owned())
}

fn managed_path(rows: Vec<RemoteWorktree>, ws_id: &str, slug: &str) -> Option<String> {
    rows.into_iter()
        // The first porcelain row is the repository's main checkout.
        .skip(1)
        .find(|row| {
            row.branch
                .as_deref()
                .and_then(ferryx_foundation::worktree_naming::parse_known_branch)
                .is_some_and(|(ws, name)| ws == ws_id && name == slug)
        })
        .map(|row| row.path)
}

fn refusal(cause: IpcError, otherwise: &str) -> String {
    tracing::warn!(?cause, "SSH worktree request failed");
    match cause.code {
        IpcErrorCode::DirtyWorktree => "DIRTY_WORKTREE",
        IpcErrorCode::WorkspaceNotFound => "PROJECT_NOT_FOUND",
        _ => otherwise,
    }
    .to_owned()
}

fn store(state: &RemoteGatewayState) -> Result<PathBuf, String> {
    state
        .ssh_store_path
        .read()
        .clone()
        .ok_or_else(|| "MACHINE_SERVICE_UNAVAILABLE".to_owned())
}

pub async fn delete_status(
    State(state): State<Arc<RemoteGatewayState>>,
    axum::extract::Query(target): axum::extract::Query<SshWorktreeTarget>,
    headers: HeaderMap,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    let _admission = match admit(state.clone(), headers, false, &id).await {
        Ok(admission) => admission,
        Err(refused) => return refused.into(),
    };
    let preview = async {
        let store = store(&state)?;
        let path = listed_path(store.clone(), &target).await?;
        ipc_ssh::preview_remote_worktree_delete(store, target.workspace_id.clone(), path)
            .await
            .map_err(|cause| refusal(cause, "MACHINE_SERVICE_UNAVAILABLE"))
    };
    match preview.await {
        Ok(preview) => response(
            200,
            serde_json::json!({
                "dirtyCount": preview.dirty_state.files.len(),
                "dirtyFiles": preview.dirty_state.files,
                "branchDeletion": preview,
                "liveSessionIds": [],
            }),
        ),
        Err(code) => failure(&code, &id),
    }
}

/// The desktop's `cmd_ssh_delete_remote_worktree`: permanent, the branch stays on the host, and
/// without `destructive` git itself refuses a dirty checkout.
pub async fn delete(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    let _admission = match admit(state.clone(), headers, true, &id).await {
        Ok(admission) => admission,
        Err(refused) => return refused.into(),
    };
    let Ok(target) = serde_json::from_slice::<SshWorktreeTarget>(&body) else {
        return failure("INVALID_REQUEST", &id);
    };
    let removal = async {
        let store = store(&state)?;
        let path = listed_path(store.clone(), &target).await?;
        ipc_ssh::delete_remote_worktree(
            store,
            target.workspace_id.clone(),
            path,
            target.destructive,
        )
        .await
        // A dropped link can hide a removal that happened.
        .map_err(|cause| refusal(cause, "OPERATION_OUTCOME_UNKNOWN"))
    };
    match removal.await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(code) => failure(&code, &id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(path: &str, branch: &str) -> RemoteWorktree {
        RemoteWorktree {
            path: path.into(),
            head: None,
            branch: Some(branch.into()),
            bare: false,
            detached: false,
        }
    }

    #[test]
    fn only_a_listed_linked_checkout_on_the_managed_branch_is_deletable() {
        let rows = || {
            vec![
                row("/repo", "ferryx/ssh-ab/main-checkout"),
                row("/repo/.ferryx-worktrees/ssh-ab/feat", "ferryx/ssh-ab/feat"),
            ]
        };
        assert_eq!(
            managed_path(rows(), "ssh-ab", "feat").as_deref(),
            Some("/repo/.ferryx-worktrees/ssh-ab/feat")
        );
        assert_eq!(managed_path(rows(), "ssh-ab", "main-checkout"), None);
        assert_eq!(managed_path(rows(), "ssh-cd", "feat"), None);
        assert_eq!(managed_path(rows(), "ssh-ab", "/repo/elsewhere"), None);
    }
}
