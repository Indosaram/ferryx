use super::*;
use crate::machine_backend::{WorkspacePane, CLOSE_UNCONFIRMED};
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

/// A managed checkout in the host's own listing.
#[derive(Debug, PartialEq)]
struct Checkout {
    path: String,
    identity: WorktreeIdentity,
    /// Another checkout listed there has the same slug, so the slug alone names neither.
    slug_shared: bool,
}

/// The one checkout of the host's own listing on this managed branch. The caller never names a path.
async fn listed_checkout(store: PathBuf, target: &SshWorktreeTarget) -> Result<Checkout, String> {
    let rows = ipc_ssh::list_remote_worktrees(store, target.workspace_id.clone())
        .await
        .map_err(|cause| refusal(cause, "MACHINE_SERVICE_UNAVAILABLE"))?;
    let (ws_id, slug) = (target.ws_id.clone(), target.slug.clone());
    ferryx_foundation::blocking::run_blocking(move || Ok(managed_checkout(rows, &ws_id, &slug)))
        .await
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_owned())?
        .ok_or_else(|| "WORKTREE_NOT_FOUND".to_owned())
}

fn managed_checkout(rows: Vec<RemoteWorktree>, ws_id: &str, slug: &str) -> Option<Checkout> {
    let named: Vec<(String, String)> = rows
        .into_iter()
        // The first porcelain row is the repository's main checkout.
        .skip(1)
        .filter_map(|row| {
            let (ws, name) = row
                .branch
                .as_deref()
                .and_then(ferryx_foundation::worktree_naming::parse_known_branch)?;
            (name == slug).then(|| (ws.to_string(), row.path.clone()))
        })
        .collect();
    let slug_shared = named.len() > 1;
    let (ws_id, path) = named.into_iter().find(|(ws, _)| ws == ws_id)?;
    Some(Checkout {
        path,
        identity: WorktreeIdentity {
            ws_id,
            slug: slug.to_owned(),
        },
        slug_shared,
    })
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

/// The `ext:` key a layout of `checkout` is saved under: `worktreePathDigest` in the UI's
/// `layoutSync.ts`.
fn external_layout_key(checkout: &str) -> String {
    let windows = checkout.starts_with(r"\\?\")
        || (checkout.as_bytes().get(1) == Some(&b':')
            && matches!(checkout.as_bytes().get(2), Some(b'/' | b'\\')));
    let canonical = if windows {
        let path = checkout.replace('\\', "/").to_lowercase();
        let path = match path.strip_prefix("//?/unc/") {
            Some(share) => format!("//{share}"),
            None => path.strip_prefix("//?/").unwrap_or(&path).to_owned(),
        };
        path.trim_end_matches('/').to_owned()
    } else {
        checkout.trim_end_matches('/').to_owned()
    };
    let hash = |seed: u32| {
        canonical.encode_utf16().fold(seed, |hash, unit| {
            (hash ^ u32::from(unit)).wrapping_mul(0x0100_0193)
        })
    };
    format!("ext:{:08x}{:08x}", hash(0x811c_9dc5), hash(0x9e37_79b9))
}

/// Whether `pane` is in `checkout`; `None` when nothing tells.
fn is_in_checkout(pane: &WorkspacePane, checkout: &Checkout) -> Option<bool> {
    let in_folder = pane
        .cwd
        .as_deref()
        .map(|cwd| is_within(cwd, &checkout.path));
    if let Some(worktree) = &pane.worktree {
        return Some(*worktree == checkout.identity || in_folder == Some(true));
    }
    if in_folder.is_some() {
        return in_folder;
    }
    let key = pane.layout_key.as_deref()?;
    match key.strip_prefix("wt:") {
        Some(slug) if slug != checkout.identity.slug => Some(false),
        Some(_) => (!checkout.slug_shared).then_some(true),
        None => key
            .starts_with("ext:")
            .then(|| key == external_layout_key(&checkout.path)),
    }
}

/// This computer's panes in a checkout of the SSH host. One pane whose place nobody knows refuses
/// the whole answer, since it could be in there.
fn in_checkout(
    panes: Vec<WorkspacePane>,
    checkout: &Checkout,
) -> Result<Vec<WorkspacePane>, String> {
    let mut inside = Vec::new();
    for pane in panes {
        if is_in_checkout(&pane, checkout).ok_or("WORKTREE_PANES_UNKNOWN")? {
            inside.push(pane);
        }
    }
    Ok(inside)
}

async fn panes_in(
    state: &RemoteGatewayState,
    target: &SshWorktreeTarget,
    checkout: &Checkout,
) -> Result<Vec<WorkspacePane>, String> {
    let services = state.machine_services.as_ref();
    let panes = services
        .ok_or("MACHINE_SERVICE_UNAVAILABLE")?
        .sessions
        .workspace_panes(&target.workspace_id)
        .await?;
    in_checkout(panes, checkout)
}

/// The ids of `panes`, and of those another device controls.
fn shown_ids(panes: Vec<WorkspacePane>) -> (Vec<String>, Vec<String>) {
    let elsewhere = panes
        .iter()
        .filter(|pane| pane.held_elsewhere)
        .map(|pane| pane.id.clone())
        .collect();
    (panes.into_iter().map(|pane| pane.id).collect(), elsewhere)
}

/// The panes a delete ends, refused when the person who confirmed it was not told of one.
async fn named_panes_in(
    state: &RemoteGatewayState,
    target: &SshWorktreeTarget,
    checkout: &Checkout,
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
    let failures = worktrees::close_each(&ids, |id| sessions.end_pane(id)).await;
    if failures.is_empty() {
        Ok(())
    } else if failures.iter().all(|failure| failure == CLOSE_UNCONFIRMED) {
        Err("WORKTREE_PANES_CLOSING".to_owned())
    } else {
        Err("WORKTREE_PANE_CLOSE_FAILED".to_owned())
    }
}

/// How often a removal is tried while the SSH host releases the lock of an ended session.
const LOCK_RELEASE_ATTEMPTS: u32 = 10;
const LOCK_RELEASE_DELAY: Duration = Duration::from_millis(500);

/// Removes the checkout. When a session holds it, `release` gets the holder git named and either
/// ends this computer's panes in it or refuses.
///
/// The desktop's counterpart is `endWorktreePanes` in `ui/src/lib/endWorktreePanes.ts`. That one
/// takes a pane whose owner session is unknown for a possible holder and closes it; here such a
/// pane releases nothing, and one of unknown place refuses the delete before any pane is closed.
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
        let checkout = listed_checkout(store.clone(), &target).await?;
        let panes = panes_in(&state, &target, &checkout).await?;
        let (live, elsewhere) = shown_ids(panes);
        ipc_ssh::preview_remote_worktree_delete(store, target.workspace_id.clone(), checkout.path)
            .await
            .map(|preview| (preview, live, elsewhere))
            .map_err(|cause| refusal(cause, "MACHINE_SERVICE_UNAVAILABLE"))
    };
    match preview.await {
        Ok((preview, live, elsewhere)) => response(
            200,
            serde_json::json!({
                "dirtyCount": preview.dirty_state.files.len(),
                "dirtyFiles": preview.dirty_state.files,
                "branchDeletion": preview,
                "liveSessionIds": live,
                "elsewhereSessionIds": elsewhere,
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
        let checkout = listed_checkout(store.clone(), &target).await?;
        let path = &checkout.path;
        let workspace = &target.workspace_id;
        // Asked before anything is removed or closed.
        let doomed: Vec<String> = named_panes_in(&state, &target, &checkout)
            .await?
            .into_iter()
            .map(|pane| pane.id)
            .collect();
        let closing = AtomicBool::new(false);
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
            let panes = named_panes_in(&state, &target, &checkout).await?;
            if !can_release(&panes, holder.as_deref()) {
                return Err("WORKTREE_BUSY".to_owned());
            }
            match end_panes(&state, panes).await {
                // The owner may still answer while the removal is tried again.
                Err(code) if code == "WORKTREE_PANES_CLOSING" => {
                    closing.store(true, Ordering::Relaxed);
                    Ok(())
                }
                ended => ended,
            }
        };
        if let Err(code) = remove_released(attempt, release).await {
            if code == "WORKTREE_BUSY" && closing.load(Ordering::Relaxed) {
                return Err("WORKTREE_PANES_CLOSING".to_owned());
            }
            return Err(code);
        }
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

    fn checkout(path: &str, ws_id: &str, slug_shared: bool) -> Checkout {
        Checkout {
            path: path.into(),
            identity: WorktreeIdentity {
                ws_id: ws_id.into(),
                slug: "feat".into(),
            },
            slug_shared,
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
            managed_checkout(rows(), "ssh-ab", "feat"),
            Some(checkout(
                "/repo/.ferryx-worktrees/ssh-ab/feat",
                "ssh-ab",
                false
            ))
        );
        assert_eq!(managed_checkout(rows(), "ssh-ab", "main-checkout"), None);
        assert_eq!(managed_checkout(rows(), "ssh-cd", "feat"), None);
        assert_eq!(managed_checkout(rows(), "ssh-ab", "/repo/elsewhere"), None);

        let mut twice = rows();
        twice.push(row("/repo/.ferryx-worktrees/ws-2/feat", "ferryx/ws-2/feat"));
        assert_eq!(
            managed_checkout(twice, "ws-2", "feat"),
            Some(checkout("/repo/.ferryx-worktrees/ws-2/feat", "ws-2", true))
        );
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
            worktree: None,
            layout_key: None,
            owner_session_id: owner.map(str::to_owned),
            held_elsewhere: false,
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
    fn a_pane_another_device_controls_is_named_among_the_live_ones() {
        let pane = |id: &str, held_elsewhere: bool| WorkspacePane {
            id: id.into(),
            cwd: None,
            worktree: None,
            layout_key: None,
            owner_session_id: None,
            held_elsewhere,
        };
        let (live, elsewhere) = shown_ids(vec![pane("a", false), pane("b", true)]);
        assert_eq!(live, ["a", "b"]);
        assert_eq!(elsewhere, ["b"]);
    }

    #[test]
    fn a_pane_is_placed_by_its_worktree_then_its_folder_then_its_layout() {
        let feat = checkout("/repo/wt/feat", "ws-1", false);
        let pane = |cwd: Option<&str>, worktree: Option<(&str, &str)>, key: Option<&str>| {
            let pane = WorkspacePane {
                id: "pane".into(),
                cwd: cwd.map(PathBuf::from),
                worktree: worktree.map(|(ws_id, slug)| WorktreeIdentity {
                    ws_id: ws_id.into(),
                    slug: slug.into(),
                }),
                layout_key: key.map(str::to_owned),
                owner_session_id: None,
                held_elsewhere: false,
            };
            is_in_checkout(&pane, &feat)
        };
        assert_eq!(pane(None, Some(("ws-1", "feat")), None), Some(true));
        assert_eq!(pane(None, Some(("ws-2", "feat")), None), Some(false));
        assert_eq!(pane(None, Some(("ws-1", "other")), None), Some(false));
        assert_eq!(pane(Some("/repo/wt/feat/src"), None, None), Some(true));
        assert_eq!(pane(Some("/repo"), None, None), Some(false));
        assert_eq!(pane(None, None, Some("wt:feat")), Some(true));
        assert_eq!(pane(None, None, Some("wt:feat-2")), Some(false));
        let key = external_layout_key("/repo/wt/feat/");
        assert_eq!(pane(None, None, Some(&key)), Some(true));
        assert_eq!(pane(None, None, Some("ext:0000000000000000")), Some(false));
        assert_eq!(pane(None, None, None), None);

        let shared = checkout("/repo/wt/feat", "ws-1", true);
        let saved = WorkspacePane {
            id: "saved".into(),
            cwd: None,
            worktree: None,
            layout_key: Some("wt:feat".into()),
            owner_session_id: None,
            held_elsewhere: false,
        };
        assert_eq!(
            in_checkout(vec![saved], &shared).map(|panes| panes.len()),
            Err("WORKTREE_PANES_UNKNOWN".to_owned())
        );
    }

    /// The same paths and values as "digests an external worktree path" in the UI's `layoutSync.test.ts`.
    #[test]
    fn an_external_layout_key_is_the_one_the_desktop_saves_under() {
        assert_eq!(external_layout_key("/repo/wt/feat"), "ext:a02f472d64efd099");
        for spelled in [r"C:\Repo\wt\Feat", r"\\?\c:\repo\wt\feat\"] {
            assert_eq!(external_layout_key(spelled), "ext:7b5d2652bc11432e");
        }
        assert_eq!(
            external_layout_key(r"\\?\UNC\Host\share\Feat"),
            "ext:6502db4a08d97a26"
        );
    }

    #[tokio::test]
    async fn a_failed_close_skips_no_other_pane() {
        let panes = ["first", "second", "third"].map(str::to_owned);
        let tried = std::cell::RefCell::new(Vec::new());
        let failures = worktrees::close_each(&panes, |id| {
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
        assert_eq!(failures, ["refused"]);
        assert_eq!(*tried.borrow(), panes);
        assert!(worktrees::close_each(&panes, |_| async { Ok(()) })
            .await
            .is_empty());
    }
}
