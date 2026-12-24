use super::*;
use crate::worktree::{CreateWorktreeOptions, WorkspaceRegistry, WorktreeError, WorktreeManager};
use serde::Deserialize;
#[cfg(test)]
#[path = "worktree_authority_tests.rs"]
mod authority_tests;
#[cfg(all(test, unix))]
#[path = "worktree_wire_proof_tests.rs"]
mod wire_proof_tests;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Mutation {
    request_id: String,
    workspace_id: String,
    worktree: WorktreeIdentity,
    base_ref: Option<String>,
    delete_branch: Option<bool>,
    expected_revision: Option<crate::scoped_contracts::Epoch>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Query {
    workspace_id: String,
    ws_id: Option<String>,
    slug: Option<String>,
}
/// A lock the user (or another tool) placed. A `ferryx:<session>` lock is session custody: the
/// live-session check reports it as `WORKTREE_BUSY`, and a stale one is refused by the manager.
fn user_lock(locked: Option<&str>) -> Option<&str> {
    locked.filter(|reason| crate::worktree::naming::parse_lock_holder(reason).is_none())
}
fn domain(error: WorktreeError) -> String {
    match error {
        WorktreeError::LockedByActiveSessions { .. } => "WORKTREE_BUSY".into(),
        WorktreeError::RetirementHandleBusy { .. } => "WORKTREE_LOCKED".into(),
        WorktreeError::WorktreeLocked { .. } => "WORKTREE_LOCKED".into(),
        WorktreeError::ParseError(code)
            if matches!(
                code.as_str(),
                "TIMEOUT" | "UNAUTHORIZED" | "OUTPUT_LIMIT_EXCEEDED"
            ) =>
        {
            code
        }
        WorktreeError::WorktreeNotFound { .. } => "WORKTREE_NOT_FOUND".into(),
        WorktreeError::NotAGitRepository { .. } => "NOT_A_GIT_REPOSITORY".into(),
        WorktreeError::DirtyWorktree { .. } => "DIRTY_WORKTREE".into(),
        WorktreeError::WriterAlreadyActive { .. } => "WORKTREE_BUSY".into(),
        WorktreeError::UnmergedBranch { .. } => "UNMERGED_BRANCH".into(),
        WorktreeError::WorktreeAlreadyExists { .. } => "WORKTREE_EXISTS".into(),
        _ => "INVALID_WORKTREE".into(),
    }
}
/// Test builds only: the real cause behind an `OPERATION_OUTCOME_UNKNOWN`, which the response
/// deliberately flattens. Printed to the test log; it changes no response, fence or mutation.
#[cfg(test)]
fn note_outcome_unknown(site: &str, catalog_path: &std::path::Path, cause: &str) {
    eprintln!(
        "OUTCOME_UNKNOWN_DIAG site={site} cause={cause:?} catalog={} catalog_dir_exists={} thread={:?}",
        catalog_path.display(),
        catalog_path.parent().is_some_and(|dir| dir.is_dir()),
        std::thread::current().name(),
    );
}

pub(crate) fn commit_legacy_revision(
    service: &crate::daemon::workspace_service::DaemonWorkspaceService,
    workspace: &str,
    removed: bool,
    deadline: Instant,
    worktree: &Worktree,
) -> Result<(), String> {
    let digest = observation_digest(workspace, &service.worktree_manager(workspace, false)?)?;
    let _publication = service
        .mutation_gate
        .try_lock_until(deadline)
        .ok_or("TIMEOUT")?;
    let mut catalog = service.catalog()?;
    catalog
        .worktree_observations
        .insert(workspace.into(), digest);
    catalog.revision.0 = catalog
        .revision
        .0
        .checked_add(1)
        .ok_or("CAPACITY_EXCEEDED")?;
    let persisted = super::super::workspace_catalog::persist(&service.catalog_path, &catalog);
    #[cfg(test)]
    if let Err(error) = &persisted {
        note_outcome_unknown(
            "commit_legacy_revision persist",
            &service.catalog_path,
            error,
        );
    }
    if persisted.is_err() {
        *service.catalog.lock() = Err("MACHINE_SERVICE_UNAVAILABLE".into());
        return Err("OPERATION_OUTCOME_UNKNOWN".into());
    }
    let revision = catalog.revision;
    *service.catalog.lock() = Ok(catalog);
    service.worktree_committed(workspace, removed, revision, worktree);
    Ok(())
}
fn budget(context: &RequestContext) -> crate::worktree::git::GitBudget {
    crate::worktree::git::GitBudget {
        deadline: context.deadline,
        revoked: context.revoked.clone(),
        cancelled: context.cancelled.clone(),
        cancellation: Some(context.cancellation.clone()),
    }
}
fn identity(workspace: &str, identity: &WorktreeIdentity) -> Result<(), String> {
    if workspace != identity.ws_id {
        return Err("WORKSPACE_ID_MISMATCH".into());
    }
    if identity.slug.trim() != identity.slug || workspace.trim() != workspace {
        return Err("INVALID_REQUEST".into());
    }
    WorktreeManager::format_branch_name(workspace, &identity.slug).map_err(domain)?;
    Ok(())
}
fn rows(workspace: &str, manager: &WorktreeManager) -> Result<Vec<Worktree>, String> {
    if !manager.is_git_backed() {
        return Ok(vec![Worktree {
            workspace_id: workspace.into(),
            managed: false,
            // A plain folder has no git checkout for a remote commit or push to target.
            root: false,
            identity: None,
            path: manager.repo_root().to_str().ok_or("INVALID_PATH")?.into(),
            head: String::new(),
            branch: None,
            bare: false,
            detached: false,
            locked: None,
            prunable: None,
        }]);
    }
    // NUL-separated porcelain preserves quotes, whitespace and Unicode paths.
    // Keep the legacy parser unchanged outside the machine projection.
    let output = crate::worktree::run_git(
        manager.repo_root(),
        &["worktree", "list", "--porcelain", "-z"],
    )
    .map_err(domain)?;
    let mut listed = Vec::new();
    let mut current: Option<crate::worktree::Worktree> = None;
    for field in output.split('\0') {
        if let Some(path) = field.strip_prefix("worktree ") {
            if let Some(row) = current.take() {
                listed.push(row);
            }
            current = Some(crate::worktree::Worktree {
                path: crate::worktree::native_git_path(path),
                head: String::new(),
                branch: None,
                bare: false,
                detached: false,
                locked: None,
                prunable: None,
            });
        } else if let Some(row) = &mut current {
            if let Some(value) = field.strip_prefix("HEAD ") {
                row.head = value.into();
            } else if let Some(value) = field.strip_prefix("branch ") {
                row.branch = Some(value.into());
            } else if field == "bare" {
                row.bare = true;
            } else if field == "detached" {
                row.detached = true;
            } else if field == "locked" || field.starts_with("locked ") {
                row.locked = Some(field.strip_prefix("locked ").unwrap_or("locked").into());
            } else if field == "prunable" || field.starts_with("prunable ") {
                row.prunable = Some(field.strip_prefix("prunable ").unwrap_or("prunable").into());
            }
        }
    }
    if let Some(row) = current {
        listed.push(row);
    }
    listed
        .into_iter()
        // A deleted or archived checkout stays in `git worktree list` until it is pruned; like
        // `WorktreeManager::list_worktrees`, it is never listed as a row.
        .filter(|row| !crate::worktree::naming::is_retired_checkout(manager.repo_root(), &row.path))
        .map(|row| {
            let info = row.orca_info();
            let identity = info
                .filter(|i| i.ws_id == workspace && row.path != manager.repo_root())
                .filter(|i| {
                    manager.worktree_path_for(&i.ws_id, &i.slug).ok().as_ref() == Some(&row.path)
                })
                .map(|i| WorktreeIdentity {
                    ws_id: i.ws_id,
                    slug: i.slug,
                });
            Ok(Worktree {
                workspace_id: workspace.into(),
                managed: identity.is_some(),
                root: row.path == manager.repo_root(),
                identity,
                path: row.path.to_str().ok_or("INVALID_PATH")?.into(),
                head: row.head,
                branch: row.branch,
                bare: row.bare,
                detached: row.detached,
                locked: row.locked,
                prunable: row.prunable,
            })
        })
        .collect()
}
fn project_worktree(
    workspace: &str,
    manager: &WorktreeManager,
    row: &crate::worktree::Worktree,
) -> Result<Worktree, String> {
    let identity = row
        .orca_info()
        .filter(|i| i.ws_id == workspace && row.path != manager.repo_root())
        .filter(|i| manager.worktree_path_for(&i.ws_id, &i.slug).ok().as_ref() == Some(&row.path))
        .map(|i| WorktreeIdentity {
            ws_id: i.ws_id,
            slug: i.slug,
        });
    Ok(Worktree {
        workspace_id: workspace.into(),
        managed: identity.is_some(),
        root: row.path == manager.repo_root(),
        identity,
        path: row.path.to_str().ok_or("INVALID_PATH")?.into(),
        head: row.head.clone(),
        branch: row.branch.clone(),
        bare: row.bare,
        detached: row.detached,
        locked: row.locked.clone(),
        prunable: row.prunable.clone(),
    })
}
fn target(
    workspace: &str,
    id: &WorktreeIdentity,
    manager: &WorktreeManager,
) -> Result<Worktree, String> {
    identity(workspace, id)?;
    let path = manager
        .worktree_path_for(workspace, &id.slug)
        .map_err(domain)?;
    let canonical = manager.canonical_allowed_path(&path).map_err(domain)?;
    if canonical != path || canonical == manager.repo_root() {
        return Err("INVALID_WORKTREE".into());
    }
    rows(workspace, manager)?
        .into_iter()
        .find(|row| row.identity.as_ref() == Some(id))
        .ok_or("WORKTREE_NOT_FOUND".into())
}
fn observed_revision(
    service: &crate::daemon::workspace_service::DaemonWorkspaceService,
    workspace: &str,
    manager: &WorktreeManager,
    context: &RequestContext,
) -> Result<crate::scoped_contracts::Epoch, String> {
    Ok(observed_rows(service, workspace, manager, context)?.0)
}
/// Observes and returns one row snapshot so a listing never re-runs
/// the Git worktree listing between the fenced digest and the response.
fn observed_rows(
    service: &crate::daemon::workspace_service::DaemonWorkspaceService,
    workspace: &str,
    manager: &WorktreeManager,
    context: &RequestContext,
) -> Result<(crate::scoped_contracts::Epoch, Vec<Worktree>), String> {
    let rows = rows(workspace, manager)?;
    let digest = rows_digest(&rows, manager)?;
    Ok((
        service.observe_worktrees(workspace, digest, context.deadline)?,
        rows,
    ))
}
fn observation_digest(workspace: &str, manager: &WorktreeManager) -> Result<String, String> {
    rows_digest(&rows(workspace, manager)?, manager)
}
fn rows_digest(rows: &[Worktree], manager: &WorktreeManager) -> Result<String, String> {
    let mut observed = Vec::new();
    for row in rows {
        if row.managed && row.prunable.is_none() {
            let path = std::path::Path::new(&row.path);
            if manager.canonical_allowed_path(path).ok().as_deref() == Some(path) {
                observed.push((row.path.clone(), manager.check_dirty(path).map_err(domain)?));
            }
        }
    }
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(rows, observed)).map_err(|_| "INVALID_WORKTREE")?)
    ))
}
/// Cross-platform ancestry test for a session working directory inside a managed
/// worktree checkout. Paths are canonicalized (or lexically folded when absent)
/// and compared at separator boundaries, so a sibling such as `/ws/foo-bar` never
/// counts as living inside `/ws/foo` while `/ws/foo/sub` does.
fn path_is_within_worktree(cwd: &std::path::Path, worktree_root: &std::path::Path) -> bool {
    within_normalized(&normalized_path(cwd), &normalized_path(worktree_root))
}

fn within_normalized(cwd: &str, root: &str) -> bool {
    if cwd == root {
        return true;
    }
    let Some(rest) = cwd.strip_prefix(root) else {
        return false;
    };
    // A filesystem root keeps its separator (`/`, `C:/`); every other root must be
    // followed by a separator so `foo-2` is not treated as a child of `foo`.
    !rest.is_empty() && (rest.starts_with('/') || root.ends_with('/'))
}

/// Canonical form when the path exists, otherwise a lexical form: verbatim Windows
/// prefixes stripped, `\` folded to `/`, `.`/trailing separators removed and case
/// folded where the filesystem is case-insensitive by default.
fn normalized_path(path: &std::path::Path) -> String {
    match std::fs::canonicalize(path) {
        Ok(canonical) => fold_path_text(canonical.to_string_lossy().as_ref()),
        Err(_) => fold_path_text(path.to_string_lossy().as_ref()),
    }
}

fn fold_path_text(raw: &str) -> String {
    let mut text = raw.replace('\\', "/");
    if let Some(rest) = text.strip_prefix("//?/UNC/") {
        text = format!("//{rest}");
    } else if let Some(rest) = text.strip_prefix("//?/") {
        text = rest.to_owned();
    }
    let rooted = text.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in text.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                let pop = parts.last().is_some_and(|last| *last != "..");
                if pop {
                    parts.pop();
                } else if !rooted {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    let cleaned = if rooted { format!("/{joined}") } else { joined };
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        cleaned.to_lowercase()
    } else {
        cleaned
    }
}

fn sessions(state: &RemoteGatewayState, path: &std::path::Path) -> Result<Vec<String>, String> {
    let backend = &state.machine_services.as_ref().expect("services").sessions;
    tokio::runtime::Handle::current().block_on(async {
        let mut live = Vec::new();
        for id in backend.list_sessions().await {
            let details = backend
                .describe_session(&id)
                .await
                .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?;
            if details.running
                && details
                    .worktree_path
                    .as_ref()
                    .is_some_and(|cwd| path_is_within_worktree(cwd, path))
            {
                live.push(id);
            }
        }
        live.sort();
        Ok(live)
    })
}
pub async fn read(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    query: Option<String>,
    preview: bool,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    execute(state, headers, false, id.clone(), move |state, headers, context| {
        let result = crate::worktree::git::with_git_budget(budget(context), || {
            authorize(state, headers)?;
            let uri: axum::http::Uri = format!("/?{}", query.as_deref().unwrap_or("")).parse().map_err(|_| "INVALID_REQUEST")?;
            let axum::extract::Query(query) = axum::extract::Query::<Query>::try_from_uri(&uri).map_err(|_| "INVALID_REQUEST")?;
            let service = &state.machine_services.as_ref().expect("services").workspaces;
            let gate = service.worktree_gate(&query.workspace_id);
            let _gate = gate.try_lock_until(context.deadline).ok_or("TIMEOUT")?;
            context.check()?;
            let manager = service.worktree_manager(&query.workspace_id, false)?;
            let (revision, listed) = observed_rows(service, &query.workspace_id, &manager, context)?;
            if !preview { return Ok(serde_json::to_value(Worktrees { revision, worktrees: listed }).expect("rows")); }
            let identity = WorktreeIdentity { ws_id: query.ws_id.ok_or("INVALID_REQUEST")?, slug: query.slug.ok_or("INVALID_REQUEST")? };
            self::identity(&query.workspace_id, &identity)?;
            let row = rows(&query.workspace_id, &manager)?.into_iter()
                .find(|row| row.identity.as_ref() == Some(&identity)).ok_or("WORKTREE_NOT_FOUND")?;
            let path = std::path::Path::new(&row.path);
            // Unlike DELETE, metadata can describe an absent checkout. Walk only
            // the derived managed path and reject symlinks before following any
            // component, including dangling links and aliases inside the jail.
            let relative = path.strip_prefix(manager.repo_root()).map_err(|_| "INVALID_WORKTREE")?;
            let mut ancestor = manager.repo_root().to_path_buf();
            let mut missing = false;
            for component in relative.components() {
                if !matches!(component, std::path::Component::Normal(_)) { return Err("INVALID_WORKTREE".into()); }
                ancestor.push(component);
                match std::fs::symlink_metadata(&ancestor) {
                    Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                        if manager.canonical_allowed_path(&ancestor).map_err(domain)? != ancestor { return Err("INVALID_WORKTREE".into()); }
                    }
                    Ok(_) => return Err("INVALID_WORKTREE".into()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => { missing = true; break; }
                    Err(_) => return Err("INVALID_WORKTREE".into()),
                }
            }
            if missing || row.prunable.is_some() {
                // The managed row's own branch: legacy rows keep their legacy prefix.
                let branch_name = match row.branch.as_deref().map(|b| b.strip_prefix("refs/heads/").unwrap_or(b)) {
                    Some(branch) => branch.to_string(),
                    None => manager.branch_name_for(&identity.ws_id, &identity.slug).map_err(domain)?,
                };
                let (branch, branch_error) = match manager.branch_deletion_preview_for_ref(&branch_name) {
                    Ok(branch) => (Some(branch), None),
                    Err(error) => {
                        let code = domain(error);
                        if matches!(code.as_str(), "TIMEOUT" | "UNAUTHORIZED" | "OUTPUT_LIMIT_EXCEEDED") { return Err(code); }
                        (None, Some(code))
                    }
                };
                return Ok(serde_json::json!({"revision":revision, "dirtyInspection":"unavailable", "dirtyFiles":null, "dirtyCount":null,
                    "branchDeletion":branch, "branchDeletionError":branch_error, "locked":row.locked, "prunable":row.prunable, "liveSessionIds":sessions(state, path)?}));
            }
            let dirty = manager.check_dirty(path).map_err(domain)?;
            let branch = manager.branch_deletion_preview(path).map_err(domain)?;
            Ok::<_, String>(serde_json::json!({"revision":revision, "dirtyFiles":dirty.files, "dirtyCount":dirty.files.len(), "branchDeletion":branch, "locked":row.locked, "prunable":row.prunable, "liveSessionIds":sessions(state, path)?}))
        });
        match result {
            Ok(value) => response(200, value),

            Err(code) => failure(&code, &id),
        }
    }).await
}

/// Authenticated local IPC uses the same daemon gate and catalog publication as HTTP.
/// These messages are never automatically resent after ambiguous delivery.
pub(crate) async fn owner_mutation(
    state: Arc<RemoteGatewayState>,
    workspace: String,
    id: crate::worktree::WorktreeIdentity,
    base: Option<String>,
    delete: Option<(bool, bool)>,
) -> Result<crate::daemon::protocol::DaemonResponse, String> {
    let id = WorktreeIdentity {
        ws_id: id.ws_id,
        slug: id.slug,
    };
    let deadline = Instant::now() + Duration::from_secs(40);
    let cancelled = CancelWork(
        Arc::new(AtomicBool::new(false)),
        Arc::new(tokio::sync::Notify::new()),
    );
    let (grant, revoked) = tokio::sync::watch::channel(false);
    let context = RequestContext {
        deadline,
        revoked,
        cancelled: cancelled.0.clone(),
        cancellation: cancelled.1.clone(),
    };
    let worker = ferryx_foundation::blocking::run_blocking(move || {
        Ok(crate::worktree::git::with_git_budget(
            budget(&context),
            || {
                let _grant = grant;
                let service = &state
                    .machine_services
                    .as_ref()
                    .ok_or("MACHINE_SERVICE_UNAVAILABLE")?
                    .workspaces;
                let _permit = service
                    .project_mutations
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| "CAPACITY_EXCEEDED")?;
                let gate = service.worktree_gate(&workspace);
                #[cfg(test)]
                probe(&state, "ownerWorktreeQueued");
                let _gate = gate.try_lock_until(deadline).ok_or("TIMEOUT")?;
                context.check()?;
                // Keep domain errors typed for Local callers; machine HTTP projection is separate.
                let typed = |error| crate::daemon::protocol::DaemonResponse::WorktreeError {
                    error: ferryx_foundation::ipc_error::IpcError::from(error),
                };
                if let Err(error) = WorkspaceRegistry::validate_workspace_id(&workspace) {
                    return Ok(typed(error));
                }
                // Local registry keys and branch namespaces are independent identities.
                // Machine HTTP requests retain their stricter identity() contract.
                if let Err(error) = WorktreeManager::format_branch_name(&id.ws_id, &id.slug) {
                    return Ok(typed(error));
                }
                if !service.catalog()?.workspaces.contains_key(&workspace) {
                    return Ok(typed(WorktreeError::WorkspaceNotFound {
                        workspace_id: workspace,
                    }));
                }
                let manager = service.worktree_manager(&workspace, false)?;
                let path = match manager.worktree_path_for(&id.ws_id, &id.slug) {
                    Ok(path) => path,
                    Err(error) => return Ok(typed(error)),
                };
                if let Some((delete_branch, destructive)) = delete {
                    // Preserve the preexisting registry's identity-missing error details.
                    // Deletion accepts a jailed prunable record even when its checkout
                    // is missing; ordinary lookup deliberately excludes those records.
                    match manager.deletion_record(&path) {
                        Err(WorktreeError::WorktreeNotFound { .. }) => {
                            return Ok(typed(WorktreeError::WorktreeIdentityNotFound {
                                workspace_id: workspace,
                                ws_id: id.ws_id,
                                slug: id.slug,
                            }))
                        }
                        Err(error) => return Ok(typed(error)),
                        Ok(record) => {
                            // A record at this path is not enough: the checkout must still be
                            // the branch this identity owns. Otherwise a slot whose branch was
                            // swapped with another slot's authorizes deleting the wrong
                            // worktree and branch. This mirrors `resolve_deletion_worktree`,
                            // which the deletion preview already uses, so preview and delete
                            // agree on what a stale identity is.
                            if !manager.is_identity_branch(
                                record.branch_short_name(),
                                &id.ws_id,
                                &id.slug,
                            ) {
                                return Ok(typed(WorktreeError::WorktreeIdentityNotFound {
                                    workspace_id: workspace,
                                    ws_id: id.ws_id,
                                    slug: id.slug,
                                }));
                            }
                        }
                    }
                    // Porcelain listing retains lock/prunable metadata that inspecting
                    // the worktree's HEAD alone does not provide.
                    let row = rows(&workspace, &manager)?
                        .into_iter()
                        .find(|row| std::path::Path::new(&row.path) == path)
                        .ok_or("WORKTREE_NOT_FOUND")?;
                    if let Some(reason) = user_lock(row.locked.as_deref()) {
                        return Ok(typed(WorktreeError::WorktreeLocked {
                            path,
                            reason: reason.to_owned(),
                        }));
                    }
                    let live_session_ids = sessions(&state, &path)?;
                    if !live_session_ids.is_empty() {
                        return Ok(typed(WorktreeError::WorktreeBusy {
                            path,
                            live_session_ids,
                        }));
                    }
                    let result = manager.delete_worktree_and_branch_with_prune_status(
                        &path,
                        delete_branch,
                        destructive,
                    );
                    // A branch cleanup error is not a rollback of successful removal.
                    if result.is_ok() || !path.exists() {
                        commit_legacy_revision(service, &workspace, true, deadline, &row)?;
                    }
                    match result {
                        Ok(pruned) => Ok(
                            crate::daemon::protocol::DaemonResponse::DeleteWorktreeOk { pruned },
                        ),
                        Err(error @ WorktreeError::WorktreeRemovedPruneFailed { .. }) => {
                            Ok(typed(error))
                        }
                        Err(source) if !path.exists() => {
                            Ok(typed(WorktreeError::WorktreeRemovedBranchRetained {
                                path,
                                branch: match row.branch.as_deref() {
                                    Some(branch) => branch
                                        .strip_prefix("refs/heads/")
                                        .unwrap_or(branch)
                                        .to_string(),
                                    None => manager
                                        .branch_name_for(&id.ws_id, &id.slug)
                                        .map_err(domain)?,
                                },
                                source: Box::new(source),
                            }))
                        }
                        Err(error) => Ok(typed(error)),
                    }
                } else {
                    let created = match manager.create_worktree(CreateWorktreeOptions {
                        ws_id: id.ws_id,
                        slug: id.slug,
                        path,
                        base_ref: base,
                    }) {
                        Ok(created) => created,
                        Err(error) => return Ok(typed(error)),
                    };
                    commit_legacy_revision(
                        service,
                        &workspace,
                        false,
                        deadline,
                        &project_worktree(&workspace, &manager, &created)?,
                    )?;
                    Ok(crate::daemon::protocol::DaemonResponse::CreateWorktreeOk {
                        worktree: created,
                    })
                }
            },
        ))
    });
    tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), worker)
        .await
        .map_err(|_| "TIMEOUT".to_owned())?
        .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_owned())?
}

pub async fn legacy(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    body: Bytes,
    delete: bool,
    deadline: Instant,
) -> Response {
    let cancelled = CancelWork(
        Arc::new(AtomicBool::new(false)),
        Arc::new(tokio::sync::Notify::new()),
    );
    let cancel = cancelled.0.clone();
    let cancellation = cancelled.1.clone();
    let result = ferryx_foundation::blocking::run_blocking(move || {
        Ok((|| -> Result<Response, String> {
            let token = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .ok_or("UNAUTHORIZED")?;
            let device = state
                .auth_manager
                .validate_token(token)
                .map_err(|_| "UNAUTHORIZED")?;
            if device.permission != DevicePermission::Control
                || device.access_scope != DeviceAccessScope::Mirror
            {
                return Err("MACHINE_ACCESS_REQUIRED".into());
            }
            let services = state
                .machine_services
                .as_ref()
                .ok_or("MACHINE_SERVICE_UNAVAILABLE")?;
            let service = &services.workspaces;
            let _permit = service
                .project_mutations
                .clone()
                .try_acquire_owned()
                .map_err(|_| "CAPACITY_EXCEEDED")?;
            let revoked = state
                .auth_manager
                .device_revocation(&device.id)
                .map_err(|_| "UNAUTHORIZED")?;
            let context = RequestContext {
                cancelled: cancel,
                cancellation,
                deadline,
                revoked,
            };
            crate::worktree::git::with_git_budget(budget(&context), || {
                let (workspace, identity, base, delete_branch) = if delete {
                    let p: super::super::protocol::RemoteDeleteWorktreeRequest =
                        serde_json::from_slice(&body).map_err(|_| "INVALID_REQUEST")?;
                    (
                        p.workspace_id,
                        p.worktree,
                        None,
                        p.delete_branch.unwrap_or(false),
                    )
                } else {
                    let p: super::super::protocol::RemoteCreateWorktreeRequest =
                        serde_json::from_slice(&body).map_err(|_| "INVALID_REQUEST")?;
                    (p.workspace_id, p.worktree, p.base_ref, false)
                };
                let gate = service.worktree_gate(&workspace);
                let _gate = gate.try_lock_until(deadline).ok_or("TIMEOUT")?;
                context.check()?;
                let manager = service.worktree_manager(&workspace, true)?;
                let path = manager
                    .worktree_path_for(&identity.ws_id, &identity.slug)
                    .map_err(domain)?;
                if delete {
                    let canonical = manager.canonical_allowed_path(&path).map_err(domain)?;
                    if canonical != path || canonical == manager.repo_root() {
                        return Err("INVALID_WORKTREE".into());
                    }
                    if !sessions(&state, &path)?.is_empty() {
                        return Err("WORKTREE_BUSY".into());
                    }
                    let row = crate::worktree::git_worktree_list(manager.repo_root())
                        .map_err(domain)?
                        .into_iter()
                        .find(|row| row.path == path)
                        .ok_or("WORKTREE_NOT_FOUND")?;
                    let event_row = project_worktree(&workspace, &manager, &row)?;
                    if user_lock(row.locked.as_deref()).is_some() {
                        return Err("WORKTREE_LOCKED".into());
                    }
                    let removed = manager.delete_worktree_and_branch(&path, delete_branch);
                    if let Err(error) = removed {
                        if path.exists() {
                            return Err(domain(error));
                        }
                        commit_legacy_revision(service, &workspace, true, deadline, &event_row)?;
                        let prune_failed =
                            matches!(error, WorktreeError::WorktreeRemovedPruneFailed { .. });
                        let mut partial = super::error(
                            if prune_failed {
                                "WORKTREE_REMOVED_PRUNE_FAILED"
                            } else {
                                "WORKTREE_REMOVED_BRANCH_RETAINED"
                            },
                            &uuid::Uuid::new_v4().to_string(),
                        );
                        if prune_failed {
                            partial
                                .details
                                .insert("pruned".into(), serde_json::json!(false));
                        }
                        partial
                            .details
                            .insert("worktreeRemoved".into(), serde_json::json!(true));
                        partial
                            .details
                            .insert("branchDeleted".into(), serde_json::json!(false));
                        return Ok(response(409, ErrorEnvelope { error: partial }));
                    }
                    commit_legacy_revision(service, &workspace, true, deadline, &event_row)?;
                    Ok((StatusCode::NO_CONTENT, [("cache-control", "no-store")]).into_response())
                } else {
                    let created = manager
                        .create_worktree(CreateWorktreeOptions {
                            ws_id: identity.ws_id,
                            slug: identity.slug,
                            path,
                            base_ref: base,
                        })
                        .map_err(domain)?;
                    commit_legacy_revision(
                        service,
                        &workspace,
                        false,
                        deadline,
                        &project_worktree(&workspace, &manager, &created)?,
                    )?;
                    Ok(response(
                        200,
                        super::super::protocol::RemoteWorktreeInfo {
                            worktree_slug: created.orca_info().map(|info| info.slug),
                            worktree_label: created.branch_short_name().map(str::to_owned),
                            attention: None,
                        },
                    ))
                }
            })
        })())
    });
    match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), result).await {
        Ok(Ok(Ok(response))) => response,
        Ok(Ok(Err(code))) => failure(&code, &uuid::Uuid::new_v4().to_string()),
        Ok(Err(_)) => failure(
            "MACHINE_SERVICE_UNAVAILABLE",
            &uuid::Uuid::new_v4().to_string(),
        ),
        Err(_) => failure("TIMEOUT", &uuid::Uuid::new_v4().to_string()),
    }
}
pub async fn mutate_worktree(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    body: Bytes,
    delete: bool,
) -> Response {
    let fallback = uuid::Uuid::new_v4().to_string();
    execute(
        state,
        headers,
        true,
        fallback.clone(),
        move |state, headers, context| {
            let mut request_id = fallback.clone();
            let result = crate::worktree::git::with_git_budget(budget(context), || {
                let device = authorize(state, headers)?;
                let payload: Mutation =
                    serde_json::from_slice(&body).map_err(|_| "INVALID_REQUEST")?;
                uuid::Uuid::parse_str(&payload.request_id).map_err(|_| "INVALID_REQUEST")?;
                request_id = payload.request_id.clone();
                identity(&payload.workspace_id, &payload.worktree)?;
                if delete
                    && (payload.expected_revision.is_none() || payload.delete_branch.is_none())
                {
                    return Err("INVALID_REQUEST".into());
                }
                let kind = if delete {
                    "removeWorktree"
                } else {
                    "createWorktree"
                };
                let digest = format!(
                    "{:x}",
                    Sha256::digest(
                        serde_json::to_vec(&(
                            kind,
                            &payload.workspace_id,
                            &payload.worktree,
                            &payload.base_ref,
                            payload.delete_branch,
                            payload.expected_revision
                        ))
                        .expect("digest")
                    )
                );
                let service = &state
                    .machine_services
                    .as_ref()
                    .expect("services")
                    .workspaces;
                if let Some(record) = service.journal.reconcile(&device, &request_id)? {
                    if record.digest != digest || record.kind != kind {
                        return Err("REQUEST_CONFLICT".into());
                    }
                    return Ok(record);
                }
                let gate = service.worktree_gate(&payload.workspace_id);
                #[cfg(test)]
                probe(state, "worktreeQueued");
                let _worktree_gate = gate.try_lock_until(context.deadline).ok_or("TIMEOUT")?;
                // Local spawn and unregister acquire this same workspace fence.
                // The global publication gate is not held during Git execution.
                context.check()?;
                authorize(state, headers)?;
                let manager = service.worktree_manager(&payload.workspace_id, false)?;
                if delete {
                    observed_revision(service, &payload.workspace_id, &manager, context)?;
                }
                let path = manager
                    .worktree_path_for(&payload.workspace_id, &payload.worktree.slug)
                    .map_err(domain)?;
                let resource =
                    serde_json::to_string(&(&payload.workspace_id, &payload.worktree, &path))
                        .expect("identity");
                if let Begin::Existing(record) =
                    service
                        .journal
                        .begin(&device, &request_id, kind, &digest, &resource)?
                {
                    return Ok(*record);
                }
                let mut side_effect_started = false;
                let outcome = (|| {
                    let catalog = service.catalog()?;
                    let event_row;
                    let outcome = if delete {
                        if payload.expected_revision != Some(catalog.revision) {
                            return Err("STALE_REVISION".into());
                        }
                        let row = target(&payload.workspace_id, &payload.worktree, &manager)?;
                        event_row = row.clone();
                        if user_lock(row.locked.as_deref()).is_some() {
                            return Err("WORKTREE_LOCKED".into());
                        }
                        if !sessions(state, &path)?.is_empty() {
                            return Err("WORKTREE_BUSY".into());
                        }
                        let dirty = manager.check_dirty(&path).map_err(domain)?;
                        if dirty.is_dirty {
                            return Err("DIRTY_WORKTREE".into());
                        }
                        if payload.delete_branch == Some(true)
                            && !manager
                                .branch_deletion_preview(&path)
                                .map_err(domain)?
                                .merged
                        {
                            return Err("UNMERGED_BRANCH".into());
                        }
                        context.check()?;
                        authorize(state, headers)?;
                        side_effect_started = true;
                        let removal = manager.safe_delete(&path);
                        if matches!(
                            removal,
                            Err(WorktreeError::WorktreeRemovedPruneFailed { .. })
                        ) {
                            let mut partial = error("WORKTREE_REMOVED_PRUNE_FAILED", &request_id);
                            partial
                                .details
                                .insert("worktreeRemoved".into(), serde_json::json!(true));
                            partial
                                .details
                                .insert("pruned".into(), serde_json::json!(false));
                            partial
                                .details
                                .insert("branchDeleted".into(), serde_json::json!(false));
                            OperationOutcome::Error { error: partial }
                        } else {
                            removal.map_err(domain)?;
                            if payload.delete_branch == Some(true) {
                                // Delete the branch the removed row was on, legacy or current.
                                let branch = match event_row.branch.as_deref() {
                                    Some(branch) => branch
                                        .strip_prefix("refs/heads/")
                                        .unwrap_or(branch)
                                        .to_string(),
                                    None => manager
                                        .branch_name_for(
                                            &payload.workspace_id,
                                            &payload.worktree.slug,
                                        )
                                        .map_err(domain)?,
                                };
                                if crate::worktree::git_branch_delete(
                                    manager.repo_root(),
                                    &branch,
                                    false,
                                )
                                .is_err()
                                {
                                    let mut partial =
                                        error("WORKTREE_REMOVED_BRANCH_RETAINED", &request_id);
                                    partial
                                        .details
                                        .insert("worktreeRemoved".into(), serde_json::json!(true));
                                    partial
                                        .details
                                        .insert("branchDeleted".into(), serde_json::json!(false));
                                    partial
                                        .details
                                        .insert("branch".into(), serde_json::json!(branch));
                                    OperationOutcome::Error { error: partial }
                                } else {
                                    OperationOutcome::NoContent
                                }
                            } else {
                                OperationOutcome::NoContent
                            }
                        }
                    } else {
                        if !manager.is_git_backed() {
                            return Err("NOT_A_GIT_REPOSITORY".into());
                        }
                        if path.exists() {
                            return Err("WORKTREE_EXISTS".into());
                        }
                        let base = payload.base_ref.as_deref().unwrap_or("HEAD");
                        if base.is_empty()
                            || base.starts_with('-')
                            || base.chars().any(char::is_control)
                        {
                            return Err("INVALID_BASE_REF".into());
                        }
                        let commit = crate::worktree::run_git(
                            manager.repo_root(),
                            &[
                                "rev-parse",
                                "--verify",
                                "--end-of-options",
                                &format!("{base}^{{commit}}"),
                            ],
                        )
                        .map_err(|error| match error {
                            WorktreeError::GitError { .. } => "BASE_REF_UNAVAILABLE".into(),
                            error => domain(error),
                        })?;
                        context.check()?;
                        authorize(state, headers)?;
                        side_effect_started = true;
                        manager
                            .create_worktree(CreateWorktreeOptions {
                                ws_id: payload.workspace_id.clone(),
                                slug: payload.worktree.slug.clone(),
                                path: path.clone(),
                                base_ref: Some(commit.trim().into()),
                            })
                            .map_err(domain)?;
                        event_row = target(&payload.workspace_id, &payload.worktree, &manager)?;
                        OperationOutcome::Worktree {
                            worktree: event_row.clone(),
                        }
                    };
                    let observation = observation_digest(&payload.workspace_id, &manager)?;
                    #[cfg(test)]
                    probe(state, "worktreePublication");
                    let _publication = service
                        .mutation_gate
                        .try_lock_until(context.deadline)
                        .ok_or("TIMEOUT")?;
                    context.check()?;
                    authorize(state, headers)?;
                    // Other workspaces may have committed while Git was running.
                    let mut catalog = service.catalog()?;
                    catalog.revision.0 = catalog
                        .revision
                        .0
                        .checked_add(1)
                        .ok_or("CAPACITY_EXCEEDED")?;
                    catalog
                        .worktree_observations
                        .insert(payload.workspace_id.clone(), observation);
                    let status = match outcome {
                        OperationOutcome::Error { .. } => 409,
                        OperationOutcome::NoContent => 204,
                        _ => 201,
                    };
                    catalog.transaction = Some(service.journal.catalog_receipt(
                        &device,
                        &request_id,
                        status,
                        outcome.clone(),
                    )?);
                    let persisted =
                        super::super::workspace_catalog::persist(&service.catalog_path, &catalog);
                    #[cfg(test)]
                    if let Err(error) = &persisted {
                        note_outcome_unknown(
                            "mutate_worktree persist",
                            &service.catalog_path,
                            error,
                        );
                    }
                    if persisted.is_err() {
                        *service.catalog.lock() = Err("MACHINE_SERVICE_UNAVAILABLE".into());
                        return Err("OPERATION_OUTCOME_UNKNOWN".into());
                    }
                    let revision = catalog.revision;
                    *service.catalog.lock() = Ok(catalog);
                    service.worktree_committed(&payload.workspace_id, delete, revision, &event_row);
                    Ok::<_, String>((status, outcome))
                })();
                #[cfg(test)]
                if let Err(code) = &outcome {
                    if code == "OPERATION_OUTCOME_UNKNOWN" || side_effect_started {
                        note_outcome_unknown(
                            &format!(
                                "mutate_worktree error (side_effect_started={side_effect_started})"
                            ),
                            &service.catalog_path,
                            code,
                        );
                    }
                }
                let (status, outcome) = match outcome {
                    Ok(value) => value,
                    Err(code) if code == "OPERATION_OUTCOME_UNKNOWN" || side_effect_started => {
                        service.journal.mark_unknown(&device, &request_id)?;
                        return Err("OPERATION_OUTCOME_UNKNOWN".into());
                    }
                    Err(code) => (
                        status(&code),
                        OperationOutcome::Error {
                            error: error(&code, &request_id),
                        },
                    ),
                };
                #[cfg(test)]
                probe(state, "worktreeJournalCompletion");
                service
                    .journal
                    .complete(&device, &request_id, status, outcome)
            });
            match result {
                Ok(record) => replay(record),
                Err(code) => failure(&code, &request_id),
            }
        },
    )
    .await
}
#[cfg(test)]
mod publication_tests {
    use super::*;

    #[tokio::test]
    async fn git_listing_marks_only_the_workspace_root_checkout_as_root() {
        // Given a git project with one managed worktree, when the phone lists its worktrees,
        // then exactly the project's own checkout is the `root` row (the target of a slugless
        // commit or push) and the managed worktree is not.
        let (root, server, workspace) = tokio::task::spawn_blocking(|| {
            let root = tempfile::tempdir().unwrap();
            let repo = root.path().join("repo");
            std::fs::create_dir(&repo).unwrap();
            let steps: [&[&str]; 5] = [
                &["init", "-q", "-b", "main"],
                &["config", "user.name", "Root listing"],
                &["config", "user.email", "root@example.invalid"],
                &["config", "commit.gpgsign", "false"],
                &["commit", "-q", "--allow-empty", "-m", "base"],
            ];
            for args in steps {
                crate::worktree::run_git(&repo, args).unwrap();
            }
            let server = crate::daemon::server::DaemonServer::new_with_paths(
                Some(root.path().join("config")),
                Some(root.path().join("auth")),
            );
            let workspaces = &server
                .remote_state()
                .machine_services
                .as_ref()
                .unwrap()
                .workspaces;
            let workspace = workspaces.register_machine(repo.to_str().unwrap()).unwrap();
            let manager = workspaces.worktree_manager(&workspace, false).unwrap();
            let path = manager.worktree_path_for(&workspace, "feat").unwrap();
            let options = CreateWorktreeOptions::new(&workspace, "feat", &path);
            manager.create_worktree(options).unwrap();
            (root, server, workspace)
        })
        .await
        .unwrap();
        let state = server.remote_state().clone();
        let pin = state
            .auth_manager
            .create_scoped_pairing_code(DevicePermission::Control, DeviceAccessScope::Machine)
            .unwrap();
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "root-listing")
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());

        let response = read(
            state.clone(),
            headers,
            Some(format!("workspaceId={workspace}")),
            false,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let listed = value["worktrees"].as_array().unwrap();
        let roots: Vec<_> = listed.iter().filter(|row| row["root"] == true).collect();
        assert_eq!(roots.len(), 1, "{value}");
        assert!(roots[0]["identity"].is_null());
        assert_eq!(roots[0]["branch"], "refs/heads/main");
        assert!(listed
            .iter()
            .any(|row| row["identity"]["slug"] == "feat" && row["root"].is_null()));
        drop(state);
        drop(server);
        tokio::task::spawn_blocking(move || root.close().unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn plain_folder_listing_returns_project_root() {
        let (root, server, workspace, path) = tokio::task::spawn_blocking(|| {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("plain-folder");
            std::fs::create_dir(&path).unwrap();
            let server = crate::daemon::server::DaemonServer::new_with_paths(
                Some(root.path().join("config")),
                Some(root.path().join("auth")),
            );
            let workspace = server
                .remote_state()
                .machine_services
                .as_ref()
                .unwrap()
                .workspaces
                .register_machine(path.to_str().unwrap())
                .unwrap();
            let path = std::fs::canonicalize(path).unwrap();
            (root, server, workspace, path)
        })
        .await
        .unwrap();
        let state = server.remote_state().clone();
        let pin = state
            .auth_manager
            .create_scoped_pairing_code(DevicePermission::Control, DeviceAccessScope::Machine)
            .unwrap();
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "folder-listing")
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());

        let response = read(
            state.clone(),
            headers.clone(),
            Some(format!("workspaceId={workspace}")),
            false,
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let listed = value["worktrees"].as_array().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["workspaceId"], workspace);
        assert_eq!(listed[0]["path"], path.to_str().unwrap());
        assert_eq!(listed[0]["managed"], false);
        assert!(listed[0]["identity"].is_null());
        assert!(
            listed[0]["root"].is_null(),
            "a plain folder is no git root checkout"
        );
        assert!(listed[0]["branch"].is_null());
        assert_eq!(listed[0]["head"], "");
        let repeated = read(
            state.clone(),
            headers,
            Some(format!("workspaceId={workspace}")),
            false,
        )
        .await;
        assert_eq!(repeated.status(), StatusCode::OK);
        let repeated = axum::body::to_bytes(repeated.into_body(), 65536)
            .await
            .unwrap();
        assert_eq!(body, repeated);
        drop(state);
        drop(server);
        tokio::task::spawn_blocking(move || root.close().unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn cancelled_publication_preserves_unknown_after_git() {
        for revoke in [false, true] {
            let (root, server, workspace) = tokio::task::spawn_blocking(|| {
                let root = tempfile::tempdir().unwrap();
                let repo = root.path().join("repo");
                std::fs::create_dir(&repo).unwrap();
                crate::worktree::run_git(&repo, &["init", "--quiet"]).unwrap();
                crate::worktree::run_git(
                    &repo,
                    &[
                        "-c",
                        "user.name=A08",
                        "-c",
                        "user.email=a08@example.invalid",
                        "commit",
                        "--allow-empty",
                        "-m",
                        "base",
                    ],
                )
                .unwrap();
                let server = crate::daemon::server::DaemonServer::new_with_paths(
                    Some(root.path().join("config")),
                    Some(root.path().join("auth")),
                );
                let workspace = server
                    .remote_state()
                    .machine_services
                    .as_ref()
                    .unwrap()
                    .workspaces
                    .register_machine(repo.to_str().unwrap())
                    .unwrap();
                (root, server, workspace)
            })
            .await
            .unwrap();
            let state = server.remote_state().clone();
            let service = &state.machine_services.as_ref().unwrap().workspaces;
            let pin = state
                .auth_manager
                .create_scoped_pairing_code(
                    super::super::super::auth::DevicePermission::Control,
                    super::super::super::auth::DeviceAccessScope::Machine,
                )
                .unwrap();
            let (token, device) = state
                .auth_manager
                .exchange_pairing_code(&pin, "publication")
                .unwrap();
            let mut headers = HeaderMap::new();
            headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
            let revision = service.catalog().unwrap().revision;
            let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let gate_service = service.clone();
            let gate_task = tokio::task::spawn_blocking(move || {
                let _gate = gate_service.mutation_gate.lock();
                locked_tx.send(()).unwrap();
                let _ = release_rx.blocking_recv();
            });
            tokio::time::timeout(Duration::from_secs(10), locked_rx)
                .await
                .unwrap()
                .unwrap();
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let entered_tx = std::sync::Mutex::new(Some(entered_tx));
            *service.transaction_probe.write() = Some(Arc::new(move |phase| {
                if phase == "worktreePublication" {
                    entered_tx.lock().unwrap().take().unwrap().send(()).unwrap();
                }
            }));
            let request = uuid::Uuid::new_v4().to_string();
            let payload = Bytes::from(serde_json::json!({"requestId":request,"workspaceId":workspace,"worktree":{"wsId":workspace,"slug":"fenced"}}).to_string());
            let task = tokio::spawn(mutate_worktree(
                state.clone(),
                headers.clone(),
                payload.clone(),
                false,
            ));
            let entered = tokio::time::timeout(Duration::from_secs(10), entered_rx).await;
            if revoke {
                assert!(state.auth_manager.revoke_device(&device.id).unwrap());
            } else {
                task.abort();
            }
            let response = task.await;
            release_tx.send(()).unwrap();
            gate_task.await.unwrap();
            let slots = tokio::time::timeout(
                Duration::from_secs(10),
                service.project_mutations.clone().acquire_many_owned(8),
            )
            .await
            .unwrap()
            .unwrap();
            *service.transaction_probe.write() = None;
            let current = service.catalog().unwrap().revision;
            let record = service
                .journal
                .reconcile(&device.id, &request)
                .unwrap()
                .unwrap();
            let manager = service.worktree_manager(&workspace, false).unwrap();
            let target = manager.worktree_path_for(&workspace, "fenced").unwrap();
            let present = tokio::task::spawn_blocking(move || target.exists())
                .await
                .unwrap();
            drop(slots);
            // An identical request must replay unknown, not repeat completed Git.
            if !revoke {
                let replay = mutate_worktree(state.clone(), headers, payload, false).await;
                assert_eq!(replay.status().as_u16(), 409);
            }
            drop(state);
            drop(server);
            tokio::task::spawn_blocking(move || root.close().unwrap())
                .await
                .unwrap();
            assert!(entered.unwrap().is_ok());
            if revoke {
                assert_eq!(response.unwrap().status().as_u16(), 401);
            } else {
                assert!(response.unwrap_err().is_cancelled());
            }
            assert_eq!(current, revision);
            assert!(present);
            assert!(matches!(record.operation, Operation::OutcomeUnknown { .. }));
            eprintln!("A08 publication revoke={revoke} git_target_exists=true catalog_unchanged=true outcome_unknown=true workers_drained=true private_root_removed=true");
        }
    }
}

#[cfg(test)]
mod ancestry_tests {
    use super::*;

    fn real(root: &std::path::Path, name: &str) -> std::path::PathBuf {
        std::fs::create_dir_all(root.join(name)).unwrap();
        root.join(name)
    }

    #[test]
    fn exact_worktree_root_matches() {
        let temp = tempfile::tempdir().unwrap();
        let root = real(temp.path(), "ws-foo");
        assert!(path_is_within_worktree(&root, &root));
    }

    #[test]
    fn nested_subdirectory_matches() {
        let temp = tempfile::tempdir().unwrap();
        let root = real(temp.path(), "ws-foo");
        let nested = real(&root, "sub/deep");
        assert!(path_is_within_worktree(&nested, &root));
        let plain = real(temp.path(), "unrelated");
        assert!(!path_is_within_worktree(&plain, &root));
    }

    #[test]
    fn sibling_prefix_is_not_a_descendant() {
        let temp = tempfile::tempdir().unwrap();
        let root = real(temp.path(), "repo");
        let sibling = real(temp.path(), "repo-2");
        assert!(!path_is_within_worktree(&sibling, &root));
        // Lexical fallback (paths do not exist) must agree with the canonical path.
        assert!(!path_is_within_worktree(
            std::path::Path::new("/tmp/ws-foo-bar"),
            std::path::Path::new("/tmp/ws-foo")
        ));
        assert!(path_is_within_worktree(
            std::path::Path::new("/tmp/ws-foo/sub/"),
            std::path::Path::new("/tmp/ws-foo")
        ));
    }

    #[test]
    fn windows_separators_and_verbatim_prefixes_normalize() {
        let root = std::path::Path::new("C:\\Repo");
        assert!(path_is_within_worktree(
            std::path::Path::new("C:\\Repo\\sub"),
            root
        ));
        assert!(path_is_within_worktree(
            std::path::Path::new("C:/Repo/sub/"),
            root
        ));
        assert!(!path_is_within_worktree(
            std::path::Path::new("C:\\Repo-2\\sub"),
            root
        ));
        assert!(path_is_within_worktree(
            std::path::Path::new("//?/C:/Repo/sub"),
            root
        ));
        assert!(path_is_within_worktree(
            std::path::Path::new("\\\\?\\UNC\\server\\share\\ws"),
            std::path::Path::new("//server/share/ws")
        ));
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn case_insensitive_filesystems_match_regardless_of_case() {
        let temp = tempfile::tempdir().unwrap();
        let root = real(temp.path(), "ws-foo");
        // Uppercase the canonical form so the check is about case folding alone,
        // not about `/var` vs `/private/var` aliasing.
        let canonical = std::fs::canonicalize(&root).unwrap();
        let upper = std::path::PathBuf::from(canonical.to_string_lossy().to_uppercase());
        assert!(path_is_within_worktree(&upper, &canonical));
        assert!(path_is_within_worktree(
            &real(&canonical, "Sub"),
            &canonical
        ));
        // Lexical fallback agrees for Windows paths that do not exist here.
        assert!(path_is_within_worktree(
            std::path::Path::new("c:\\Repo\\sub"),
            std::path::Path::new("C:\\REPO")
        ));
    }
}

#[cfg(test)]
mod retired_rows_tests {
    use super::*;
    use crate::worktree::{naming, run_git};

    /// F3 step 8: a phone delete retires the checkout into `.trash`, where `git worktree list`
    /// still shows it on its managed branch until it is pruned. The machine listing must drop it
    /// (and an archived one), exactly like `WorktreeManager::list_worktrees`.
    #[test]
    fn rows_skip_trashed_and_archived_checkouts() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init", "--quiet"]).unwrap();
        run_git(
            &repo,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "base",
            ],
        )
        .unwrap();
        let manager = WorktreeManager::new(&repo)
            .with_settings_path(Some(temp.path().join("worktree-settings.json")));
        let managed = manager.repo_root().join(naming::WORKTREE_DIR);
        let live = managed.join("ws").join("live");
        let trashed = naming::trash_dir_for(&managed, "ws", "gone", 1);
        let archived = naming::archive_dir_for(&managed, "ws", "old", 2);
        for (path, branch) in [
            (&live, "ferryx/ws/live"),
            (&trashed, "ferryx/ws/gone"),
            (&archived, "ferryx/ws/old"),
        ] {
            let git_path = crate::worktree::git::strip_verbatim_prefix(path.to_str().unwrap());
            run_git(
                manager.repo_root(),
                &[
                    "worktree",
                    "add",
                    "--quiet",
                    "-b",
                    branch,
                    git_path.as_str(),
                ],
            )
            .unwrap();
        }
        let listed = run_git(manager.repo_root(), &["worktree", "list", "--porcelain"]).unwrap();
        assert!(listed.contains("refs/heads/ferryx/ws/gone"), "{listed}");
        assert!(listed.contains("refs/heads/ferryx/ws/old"), "{listed}");

        let rows = rows("ws", &manager).unwrap();
        let branches: Vec<_> = rows.iter().map(|row| row.branch.as_deref()).collect();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(
            branches.contains(&Some("refs/heads/ferryx/ws/live")),
            "{rows:?}"
        );
        for row in &rows {
            let path = std::path::Path::new(&row.path);
            assert!(
                !naming::is_retired_checkout(manager.repo_root(), path),
                "{row:?}"
            );
        }
    }
}
