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
    /// The panes the status answer named to the person who confirms: a delete ends no others.
    #[serde(default)]
    session_ids: Vec<String>,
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
    let fold = |path: &str| {
        let path = path.replace('\\', "/");
        let path = path.strip_prefix("//?/").unwrap_or(&path);
        let path = path.trim_end_matches('/');
        if path.as_bytes().get(1) == Some(&b':') {
            path.to_lowercase()
        } else {
            path.to_owned()
        }
    };
    fold(&cwd.to_string_lossy())
        .strip_prefix(&fold(checkout))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// This computer's panes in a checkout of the SSH host. One pane whose place nobody knows refuses
/// the whole answer, since it could be in there.
fn in_checkout(
    mut panes: Vec<WorkspacePane>,
    checkout: &str,
    slug: &str,
) -> Result<Vec<WorkspacePane>, String> {
    if panes
        .iter()
        .any(|pane| pane.cwd.is_none() && pane.worktree_slug.is_none())
    {
        return Err("WORKTREE_PANES_UNKNOWN".to_owned());
    }
    // The folder decides: a worktree of another project copy can carry the same name.
    panes.retain(|pane| match pane.cwd.as_deref() {
        Some(cwd) => is_within(cwd, checkout),
        None => pane.worktree_slug.as_deref() == Some(slug),
    });
    Ok(panes)
}

async fn panes_in(
    state: &RemoteGatewayState,
    target: &SshWorktreeTarget,
    checkout: &str,
) -> Result<Vec<WorkspacePane>, String> {
    let services = state.machine_services.as_ref();
    let panes = services
        .ok_or("MACHINE_SERVICE_UNAVAILABLE")?
        .sessions
        .workspace_panes(&target.workspace_id)
        .await?;
    in_checkout(panes, checkout, &target.slug)
}

/// The panes a delete ends, refused when the person who confirmed it was not told of one.
async fn named_panes_in(
    state: &RemoteGatewayState,
    target: &SshWorktreeTarget,
    checkout: &str,
) -> Result<Vec<WorkspacePane>, String> {
    let panes = panes_in(state, target, checkout).await?;
    if panes
        .iter()
        .any(|pane| !target.session_ids.contains(&pane.id))
    {
        return Err("WORKTREE_PANES_CHANGED".to_owned());
    }
    Ok(panes)
}

/// Whether ending `panes` can release a lock of `holder`. A pane without a known session has
/// nothing here that could end the holder.
fn can_release(panes: &[WorkspacePane], holder: Option<&str>) -> bool {
    panes
        .iter()
        .any(|pane| holder.is_none() || pane.owner_session_id.as_deref() == holder)
}

async fn end_panes(state: &RemoteGatewayState, panes: Vec<WorkspacePane>) -> Result<(), String> {
    let services = state.machine_services.as_ref();
    let sessions = &services.ok_or("MACHINE_SERVICE_UNAVAILABLE")?.sessions;
    let ids: Vec<String> = panes.into_iter().map(|pane| pane.id).collect();
    if worktrees::close_each(&ids, |id| sessions.end_pane(id)).await {
        Ok(())
    } else {
        Err("WORKTREE_PANE_CLOSE_FAILED".to_owned())
    }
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
        let panes = panes_in(&state, &target, &path).await?;
        let live: Vec<String> = panes.into_iter().map(|pane| pane.id).collect();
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
        // Asked before anything is removed or closed.
        let doomed: Vec<String> = named_panes_in(&state, &target, &path)
            .await?
            .into_iter()
            .map(|pane| pane.id)
            .collect();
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
            let panes = named_panes_in(&state, &target, &path).await?;
            if !can_release(&panes, holder.as_deref()) {
                return Err("WORKTREE_BUSY".to_owned());
            }
            end_panes(&state, panes).await
        };
        remove_released(attempt, release).await?;
        // Panes that held no lock would come back in a folder that is gone.
        let services = state.machine_services.as_ref();
        let sessions = &services.ok_or("MACHINE_SERVICE_UNAVAILABLE")?.sessions;
        let ended = match sessions.workspace_panes(workspace).await {
            Ok(mut left) => {
                left.retain(|pane| doomed.contains(&pane.id));
                end_panes(&state, left).await
            }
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
            worktree_slug: None,
            owner_session_id: owner.map(str::to_owned),
        };
        assert!(can_release(&[pane(Some("a")), pane(Some("b"))], Some("b")));
        assert!(!can_release(&[pane(None)], Some("b")));
        assert!(can_release(&[pane(None)], None));
        assert!(!can_release(&[pane(Some("a"))], Some("b")));
        assert!(!can_release(&[], Some("b")));

        let within = |cwd: &str| is_within(std::path::Path::new(cwd), "/repo/wt/feat");
        assert!(within("/repo/wt/feat") && within("/repo/wt/feat/src"));
        assert!(!within("/repo/wt/feat-2") && !within("/repo"));
        let windows = |cwd: &str| is_within(std::path::Path::new(cwd), "C:/repo/wt/feat");
        assert!(windows(r"\\?\c:\Repo\wt\feat\src") && !windows(r"C:\repo\wt\feat-2"));
    }

    #[test]
    fn a_pane_of_unknown_place_refuses_and_a_saved_worktree_places_one() {
        let pane = |id: &str, cwd: Option<&str>, slug: Option<&str>| WorkspacePane {
            id: id.into(),
            cwd: cwd.map(PathBuf::from),
            worktree_slug: slug.map(str::to_owned),
            owner_session_id: None,
        };
        let known = || {
            vec![
                pane("folder", Some("/repo/wt/feat/src"), None),
                pane("layout", None, Some("feat")),
                pane("main", Some("/repo"), None),
                pane("other", None, Some("feat-2")),
            ]
        };
        let ids = |panes: Vec<WorkspacePane>| {
            let ids = panes.into_iter().map(|pane| pane.id);
            ids.collect::<Vec<_>>()
        };
        let inside = in_checkout(known(), "/repo/wt/feat", "feat").map(ids);
        assert_eq!(inside, Ok(vec!["folder".to_owned(), "layout".to_owned()]));

        let mut lost = known();
        lost.push(pane("lost", None, None));
        assert_eq!(
            in_checkout(lost, "/repo/wt/feat", "feat").map(ids),
            Err("WORKTREE_PANES_UNKNOWN".to_owned())
        );
    }

    #[tokio::test]
    async fn a_failed_close_skips_no_other_pane() {
        let panes = ["first", "second", "third"].map(str::to_owned);
        let tried = std::cell::RefCell::new(Vec::new());
        let all = worktrees::close_each(&panes, |id| {
            tried.borrow_mut().push(id.to_owned());
            async move {
                if id == "first" {
                    Err("refused".to_owned())
                } else {
                    Ok(())
                }
            }
        })
        .await;
        assert!(!all);
        assert_eq!(*tried.borrow(), panes);
        assert!(worktrees::close_each(&panes, |_| async { Ok(()) }).await);
    }
}
