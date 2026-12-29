use super::*;
use crate::machine_backend::WorkspacePane;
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
        IpcErrorCode::WorktreeLocked if session_held(&cause) => "WORKTREE_BUSY",
        IpcErrorCode::WorktreeLocked => "WORKTREE_LOCKED",
        IpcErrorCode::WorkspaceNotFound => "PROJECT_NOT_FOUND",
        _ => otherwise,
    }
    .to_owned()
}

/// Whether a terminal of the SSH host's own daemon holds the lock that refused a removal.
fn session_held(cause: &IpcError) -> bool {
    cause.code == IpcErrorCode::WorktreeLocked
        && cause
            .details
            .as_ref()
            .is_some_and(|details| details["sessionHeld"] == true)
}

/// Both paths are the SSH host's, so neither can be looked up here.
fn is_within(cwd: &std::path::Path, checkout: &str) -> bool {
    let cwd = cwd.to_string_lossy().replace('\\', "/");
    let checkout = checkout.replace('\\', "/");
    cwd.strip_prefix(checkout.trim_end_matches('/'))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// This computer's panes in a checkout of the SSH host, among them the one behind `holder`.
async fn panes_in(
    state: &RemoteGatewayState,
    workspace_id: &str,
    checkout: &str,
    holder: Option<&str>,
) -> Result<Vec<WorkspacePane>, String> {
    let services = state.machine_services.as_ref();
    let mut panes = services
        .ok_or("MACHINE_SERVICE_UNAVAILABLE")?
        .sessions
        .workspace_panes(workspace_id)
        .await?;
    panes.retain(|pane| {
        pane.cwd
            .as_deref()
            .is_some_and(|cwd| is_within(cwd, checkout))
            || (holder.is_some() && pane.owner_session_id.as_deref() == holder)
    });
    Ok(panes)
}

/// Whether ending `panes` can release a lock of `holder`; an unknown session may be the one.
fn can_release(panes: &[WorkspacePane], holder: Option<&str>) -> bool {
    panes.iter().any(|pane| {
        holder.is_none()
            || pane.owner_session_id.is_none()
            || pane.owner_session_id.as_deref() == holder
    })
}

/// Every pane gets its close even when another one fails.
async fn end_panes(state: &RemoteGatewayState, panes: Vec<WorkspacePane>) -> Result<(), String> {
    let services = state.machine_services.as_ref();
    let sessions = &services.ok_or("MACHINE_SERVICE_UNAVAILABLE")?.sessions;
    let mut closes = Vec::with_capacity(panes.len());
    for pane in &panes {
        closes.push(sessions.end_pane(&pane.id));
    }
    let mut answer = Ok(());
    for closed in futures_util::future::join_all(closes).await {
        if let Err(error) = closed {
            tracing::warn!(%error, "a pane of a deleted SSH worktree could not be closed");
            answer = Err("WORKTREE_BUSY".to_owned());
        }
    }
    answer
}

/// How often a removal is tried while the SSH host releases the lock of an ended session.
const LOCK_RELEASE_ATTEMPTS: u32 = 10;
const LOCK_RELEASE_DELAY: Duration = Duration::from_millis(500);

/// Removes the checkout. When a session holds it, `release` gets the holder git named and either
/// ends this computer's panes in it or refuses.
async fn remove_released<A, R>(
    mut attempt: impl FnMut() -> A,
    release: impl FnOnce(Option<String>) -> R,
) -> Result<(), String>
where
    A: std::future::Future<Output = Result<String, IpcError>>,
    R: std::future::Future<Output = Result<(), String>>,
{
    // A dropped link can hide a removal that happened.
    let refused = |cause| refusal(cause, "OPERATION_OUTCOME_UNKNOWN");
    match attempt().await {
        Ok(_) => return Ok(()),
        Err(cause) if session_held(&cause) => {
            let holder = cause
                .details
                .as_ref()
                .and_then(|details| details["lockHolder"].as_str())
                .map(str::to_owned);
            release(holder).await?;
        }
        Err(cause) => return Err(refused(cause)),
    }
    let mut left = LOCK_RELEASE_ATTEMPTS;
    loop {
        left -= 1;
        match attempt().await {
            Ok(_) => return Ok(()),
            Err(cause) if left > 0 && session_held(&cause) => {
                tokio::time::sleep(LOCK_RELEASE_DELAY).await;
            }
            Err(cause) => return Err(refused(cause)),
        }
    }
}

fn store(state: &RemoteGatewayState) -> Result<PathBuf, String> {
    state
        .ssh_store_path
        .read()
        .clone()
        .ok_or_else(|| "MACHINE_SERVICE_UNAVAILABLE".to_owned())
}

/// This computer's running terminals that a deletion of the checkout ends.
async fn running_in(
    state: &RemoteGatewayState,
    workspace_id: &str,
    checkout: &str,
) -> Result<Vec<String>, String> {
    let panes = panes_in(state, workspace_id, checkout, None).await?;
    let services = state.machine_services.as_ref();
    let sessions = &services.ok_or("MACHINE_SERVICE_UNAVAILABLE")?.sessions;
    let mut live = Vec::new();
    for pane in panes {
        let described = sessions.describe_session(&pane.id).await;
        if described.is_ok_and(|details| details.running) {
            live.push(pane.id);
        }
    }
    Ok(live)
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
        let live = running_in(&state, &target.workspace_id, &path).await?;
        ipc_ssh::preview_remote_worktree_delete(store, target.workspace_id.clone(), path)
            .await
            .map(|preview| (preview, live))
            .map_err(|cause| refusal(cause, "MACHINE_SERVICE_UNAVAILABLE"))
    };
    match preview.await {
        Ok((preview, live)) => response(
            200,
            serde_json::json!({
                "dirtyCount": preview.dirty_state.files.len(),
                "dirtyFiles": preview.dirty_state.files,
                "branchDeletion": preview,
                "liveSessionIds": live,
            }),
        ),
        Err(code) => failure(&code, &id),
    }
}

/// The desktop's `cmd_ssh_delete_remote_worktree`: permanent, the branch stays on the host, and
/// without `destructive` git itself refuses a dirty checkout. This computer's panes in the checkout
/// end with it; one that another computer's pane holds is refused.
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
        let workspace = &target.workspace_id;
        let attempt = || {
            ipc_ssh::delete_remote_worktree(
                store.clone(),
                workspace.clone(),
                path.clone(),
                target.destructive,
            )
        };
        let release = |holder: Option<String>| async {
            let holder = holder;
            if !target.destructive {
                // Git names the lock before the changes: a removal it would still refuse ends no
                // pane.
                let preview = ipc_ssh::preview_remote_worktree_delete(
                    store.clone(),
                    workspace.clone(),
                    path.clone(),
                )
                .await
                .map_err(|cause| refusal(cause, "MACHINE_SERVICE_UNAVAILABLE"))?;
                if preview.dirty_state.is_dirty {
                    return Err("DIRTY_WORKTREE".to_owned());
                }
            }
            let panes = panes_in(&state, workspace, &path, holder.as_deref()).await?;
            if !can_release(&panes, holder.as_deref()) {
                return Err("WORKTREE_BUSY".to_owned());
            }
            end_panes(&state, panes).await
        };
        remove_released(attempt, release).await?;
        // Panes that held no lock would come back in a folder that is gone.
        let ended = match panes_in(&state, workspace, &path, None).await {
            Ok(left) => end_panes(&state, left).await,
            Err(code) => Err(code),
        };
        if let Err(code) = ended {
            tracing::warn!(%code, "panes of a deleted SSH worktree are left open");
        }
        Ok::<_, String>(())
    };
    match removal.await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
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

    fn locked(holder: Option<&str>) -> IpcError {
        IpcError::new(IpcErrorCode::WorktreeLocked, "locked").with_details(serde_json::json!({
            "sessionHeld": holder.is_some(),
            "lockHolder": holder,
        }))
    }

    #[tokio::test]
    async fn a_checkout_held_by_a_session_is_removed_only_after_its_release() {
        let released = std::cell::RefCell::new(None);
        let attempt = || {
            let free = released.borrow().is_some();
            async move {
                if free {
                    Ok(String::new())
                } else {
                    Err(locked(Some("owner-1")))
                }
            }
        };
        let answer = remove_released(attempt, |holder| {
            *released.borrow_mut() = holder;
            async { Ok(()) }
        })
        .await;
        assert_eq!(answer, Ok(()));
        assert_eq!(released.borrow().as_deref(), Some("owner-1"));
    }

    #[tokio::test]
    async fn a_refused_release_and_a_users_own_lock_remove_nothing() {
        let tries = std::cell::Cell::new(0);
        let attempt = |holder: Option<&'static str>| {
            let tries = &tries;
            move || {
                tries.set(tries.get() + 1);
                async move { Err(locked(holder)) }
            }
        };
        let refused = remove_released(attempt(Some("elsewhere")), |_| async {
            Err("WORKTREE_BUSY".to_owned())
        });
        assert_eq!(refused.await, Err("WORKTREE_BUSY".to_owned()));
        let user = remove_released(attempt(None), |_| async {
            Err("a pane was ended".to_owned())
        });
        assert_eq!(user.await, Err("WORKTREE_LOCKED".to_owned()));
        assert_eq!(tries.get(), 2);
    }

    #[test]
    fn only_a_pane_that_may_hold_the_lock_releases_it() {
        let pane = |owner: Option<&str>| WorkspacePane {
            id: "pane".into(),
            cwd: None,
            owner_session_id: owner.map(str::to_owned),
        };
        assert!(can_release(&[pane(Some("a")), pane(Some("b"))], Some("b")));
        assert!(can_release(&[pane(None)], Some("b")));
        assert!(!can_release(&[pane(Some("a"))], Some("b")));
        assert!(!can_release(&[], Some("b")));

        let within = |cwd: &str| is_within(std::path::Path::new(cwd), "/repo/wt/feat");
        assert!(within("/repo/wt/feat") && within("/repo/wt/feat/src"));
        assert!(!within("/repo/wt/feat-2") && !within("/repo"));
    }
}
