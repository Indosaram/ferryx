use super::*;
use crate::machine_backend::MachineServices;
use crate::worktree::{CreateWorktreeOptions, WorkspaceRegistry, WorktreeError, WorktreeManager};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Mutation {
    request_id: String,
    workspace_id: String,
    worktree: WorktreeIdentity,
    base_ref: Option<String>,
    delete_branch: Option<bool>,
    #[serde(default)]
    destructive: Option<bool>,
    /// Answer a delete with the retirement receipt (200) instead of 204.
    #[serde(default)]
    receipt: Option<bool>,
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
pub fn domain(error: WorktreeError) -> String {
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
#[cfg(any(test, feature = "test-support"))]
fn note_outcome_unknown(site: &str, catalog_path: &std::path::Path, cause: &str) {
    eprintln!(
        "OUTCOME_UNKNOWN_DIAG site={site} cause={cause:?} catalog={} catalog_dir_exists={} thread={:?}",
        catalog_path.display(),
        catalog_path.parent().is_some_and(|dir| dir.is_dir()),
        std::thread::current().name(),
    );
}

pub fn commit_legacy_revision(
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
    catalog.revision.0 = catalog
        .revision
        .0
        .checked_add(1)
        .ok_or("CAPACITY_EXCEEDED")?;
    let worktree_revision = catalog.next_worktree_revision_after_mutation(workspace)?;
    catalog.worktree_observations.insert(
        workspace.into(),
        super::super::workspace_catalog::encode_worktree_observation(worktree_revision, &digest),
    );
    let persisted = super::super::workspace_catalog::persist(&service.catalog_path, &catalog);
    #[cfg(any(test, feature = "test-support"))]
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
pub fn identity(workspace: &str, identity: &WorktreeIdentity) -> Result<(), String> {
    if workspace != identity.ws_id {
        return Err("WORKSPACE_ID_MISMATCH".into());
    }
    if identity.slug.trim() != identity.slug || workspace.trim() != workspace {
        return Err("INVALID_REQUEST".into());
    }
    WorktreeManager::format_branch_name(workspace, &identity.slug).map_err(domain)?;
    Ok(())
}
pub fn rows(workspace: &str, manager: &WorktreeManager) -> Result<Vec<Worktree>, String> {
    if !manager.git_backing().map_err(domain)? {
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
        .map(|mut row| {
            // Git calls every checkout it cannot see prunable. One whose folder exists but cannot
            // be read is not gone.
            if row.prunable.is_some()
                && matches!(
                    manager.canonical_allowed_path(&row.path),
                    Err(WorktreeError::Io(_))
                )
            {
                row.prunable = None;
            }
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
pub fn target(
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

/// A delete preview's live panes: the ones a person may see, and whether the supervisor's work
/// runs there too (which blocks the delete the same way, see [`busy_code`]).
fn preview_sessions(
    state: &RemoteGatewayState,
    path: &std::path::Path,
) -> Result<(Vec<String>, bool), String> {
    let backend = &state.machine_services.as_ref().expect("services").sessions;
    let (shown, hidden): (Vec<String>, Vec<String>) = sessions(state, path)?
        .into_iter()
        .partition(|id| backend.shown_to_people(id));
    Ok((shown, !hidden.is_empty()))
}

/// The refusal for a delete while panes still run in the worktree: the supervisor's work when any
/// of them is one of its panes (they are in no listing a person reads, so naming terminals would
/// send him looking for ones he cannot find), else `WORKTREE_BUSY`.
fn busy_code(state: &RemoteGatewayState, live: &[String]) -> &'static str {
    let backend = &state.machine_services.as_ref().expect("services").sessions;
    if live.iter().any(|id| !backend.shown_to_people(id)) {
        ferryx_foundation::role_pane_codes::WORKTREE_SUPERVISOR_WORK
    } else {
        "WORKTREE_BUSY"
    }
}

pub fn sessions(state: &RemoteGatewayState, path: &std::path::Path) -> Result<Vec<String>, String> {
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
        // A hidden worker waiting for its restore after a restart has no running process yet,
        // but deleting its checkout would leave that restore pointed at a gone folder.
        for (id, cwd) in backend.hidden_open_panes() {
            if path_is_within_worktree(&cwd, path) && !live.contains(&id) {
                live.push(id);
            }
        }
        live.sort();
        Ok(live)
    })
}

/// Ends the panes a deleted checkout leaves behind. None of them runs, since a running one refuses
/// the deletion, but one waiting for its restore would come back in a folder that is gone.
async fn end_left_panes(services: Arc<MachineServices>, workspace: String, path: PathBuf) {
    let sessions = &services.sessions;
    let mut panes = match sessions.workspace_panes(&workspace).await {
        Ok(panes) => panes,
        Err(error) => {
            tracing::warn!(%error, "panes of a deleted worktree are left open");
            return;
        }
    };
    panes.retain(|pane| {
        let cwd = pane.cwd.as_deref();
        cwd.is_some_and(|cwd| path_is_within_worktree(cwd, &path))
    });
    let ids: Vec<String> = panes.into_iter().map(|pane| pane.id).collect();
    close_each(&ids, |id| sessions.end_pane(id)).await;
}

/// Gives every pane its close even when another one fails, and answers the failures.
pub(super) async fn close_each<'a, F>(
    panes: &'a [String],
    mut close: impl FnMut(&'a str) -> F,
) -> Vec<String>
where
    F: std::future::Future<Output = Result<(), String>>,
{
    let mut closes = Vec::with_capacity(panes.len());
    for id in panes {
        closes.push(close(id));
    }
    let mut failures = Vec::new();
    let answers = futures_util::future::join_all(closes).await;
    for (id, answer) in panes.iter().zip(answers) {
        if let Err(error) = answer {
            tracing::warn!(session_id = %id, %error, "a pane could not be closed for a worktree deletion");
            failures.push(error);
        }
    }
    failures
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
            let _gate = gate.try_read_until(context.deadline).ok_or("TIMEOUT")?;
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
                let (shown, supervisor_work) = preview_sessions(state, path)?;
                return Ok(serde_json::json!({"revision":revision, "dirtyInspection":"unavailable", "dirtyFiles":null, "dirtyCount":null,
                    "branchDeletion":branch, "branchDeletionError":branch_error, "locked":row.locked, "prunable":row.prunable, "liveSessionIds":shown, "supervisorWork":supervisor_work}));
            }
            let dirty = manager.check_dirty(path).map_err(domain)?;
            let branch = manager.branch_deletion_preview(path).map_err(domain)?;
            let (shown, supervisor_work) = preview_sessions(state, path)?;
            Ok::<_, String>(serde_json::json!({"revision":revision, "dirtyFiles":dirty.files, "dirtyCount":dirty.files.len(), "branchDeletion":branch, "locked":row.locked, "prunable":row.prunable, "liveSessionIds":shown, "supervisorWork":supervisor_work}))
        });
        match result {
            Ok(value) => response(200, value),

            Err(code) => failure(&code, &id),
        }
    }).await
}

/// Authenticated local IPC uses the same daemon gate and catalog publication as HTTP.
/// These messages are never automatically resent after ambiguous delivery.
pub async fn owner_mutation(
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
                #[cfg(any(test, feature = "test-support"))]
                probe(&state, "ownerWorktreeQueued");
                let _gate = gate.try_write_until(deadline).ok_or("TIMEOUT")?;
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
                    if busy_code(&state, &live_session_ids)
                        == ferryx_foundation::role_pane_codes::WORKTREE_SUPERVISOR_WORK
                    {
                        return Ok(crate::daemon::protocol::DaemonResponse::WorktreeError {
                            error: ferryx_foundation::ipc_error::IpcError::new(
                                ferryx_foundation::ipc_error::IpcErrorCode::Custom(
                                    ferryx_foundation::role_pane_codes::WORKTREE_SUPERVISOR_WORK
                                        .into(),
                                ),
                                "The supervisor's work is still running in this worktree. Delete it once that work has ended.",
                            )
                            .with_details(serde_json::json!({ "path": path })),
                        });
                    }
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
                let _gate = gate.try_write_until(deadline).ok_or("TIMEOUT")?;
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
                    let live = sessions(&state, &path)?;
                    if !live.is_empty() {
                        return Err(busy_code(&state, &live).into());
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
            let mut retired = None;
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
                            payload.destructive,
                            payload.receipt,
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
                #[cfg(any(test, feature = "test-support"))]
                probe(state, "worktreeQueued");
                let _worktree_gate = gate.try_write_until(context.deadline).ok_or("TIMEOUT")?;
                // Local spawn and unregister acquire this same workspace fence.
                // The global publication gate is not held during Git execution.
                context.check()?;
                authorize(state, headers)?;
                let manager = service.worktree_manager(&payload.workspace_id, false)?;
                let observed_worktree_revision = if delete {
                    Some(observed_revision(
                        service,
                        &payload.workspace_id,
                        &manager,
                        context,
                    )?)
                } else {
                    None
                };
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
                    let event_row;
                    let outcome = if delete {
                        if payload.expected_revision != observed_worktree_revision {
                            return Err("STALE_REVISION".into());
                        }
                        let row = target(&payload.workspace_id, &payload.worktree, &manager)?;
                        event_row = row.clone();
                        if user_lock(row.locked.as_deref()).is_some() {
                            return Err("WORKTREE_LOCKED".into());
                        }
                        let live = sessions(state, &path)?;
                        if !live.is_empty() {
                            return Err(busy_code(state, &live).into());
                        }
                        let destructive = payload.destructive == Some(true);
                        if !destructive {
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
                        }
                        context.check()?;
                        authorize(state, headers)?;
                        side_effect_started = true;
                        // Retirement keeps the branch checked out; the manager detaches it
                        // before deleting the branch.
                        let delete_branch = payload.delete_branch == Some(true);
                        let started_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE")?
                            .as_millis() as u64;
                        let removal = manager
                            .delete_worktree_and_branch_with_prune_status(
                                &path,
                                delete_branch,
                                destructive,
                            )
                            .map(|_| ());
                        if removal.is_ok() || !path.exists() {
                            tokio::runtime::Handle::current().spawn(end_left_panes(
                                state.machine_services.clone().expect("services"),
                                payload.workspace_id.clone(),
                                path.clone(),
                            ));
                        }
                        // These are refused before anything is touched (the checkout turned
                        // dirty after the check above, for one): answer them, not "unknown".
                        if matches!(
                            removal,
                            Err(WorktreeError::DirtyWorktree { .. }
                                | WorktreeError::UnmergedBranch { .. }
                                | WorktreeError::WriterAlreadyActive { .. }
                                | WorktreeError::WorktreeLocked { .. })
                        ) && path.exists()
                        {
                            side_effect_started = false;
                        }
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
                        } else if delete_branch && removal.is_err() && !path.exists() {
                            // The branch the removed row was on, legacy or current.
                            let branch = match event_row.branch.as_deref() {
                                Some(branch) => branch
                                    .strip_prefix("refs/heads/")
                                    .unwrap_or(branch)
                                    .to_string(),
                                None => manager
                                    .branch_name_for(&payload.workspace_id, &payload.worktree.slug)
                                    .map_err(domain)?,
                            };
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
                            removal.map_err(domain)?;
                            if payload.receipt == Some(true) {
                                // The removal already happened: an unreadable receipt store only
                                // costs the Restore offer, never the delete's answer.
                                match manager.retired_worktrees() {
                                    Ok(receipts) => {
                                        retired = receipts
                                            .into_iter()
                                            .filter(|row| {
                                                row.original_path == path
                                                    && row.retired_at_ms >= started_ms
                                            })
                                            .max_by_key(|row| row.retired_at_ms)
                                            .map(|row| {
                                                serde_json::json!({
                                                    "id": row.id,
                                                    "tier": row.tier,
                                                    "autoPurgeAtMs": row.auto_purge_at_ms,
                                                })
                                            });
                                    }
                                    Err(error) => {
                                        tracing::warn!(%error, "retirement receipt read failed")
                                    }
                                }
                            }
                            OperationOutcome::NoContent
                        }
                    } else {
                        if !manager.git_backing().map_err(domain)? {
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
                    #[cfg(any(test, feature = "test-support"))]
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
                    let worktree_revision =
                        catalog.next_worktree_revision_after_mutation(&payload.workspace_id)?;
                    catalog.worktree_observations.insert(
                        payload.workspace_id.clone(),
                        super::super::workspace_catalog::encode_worktree_observation(
                            worktree_revision,
                            &observation,
                        ),
                    );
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
                    #[cfg(any(test, feature = "test-support"))]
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
                #[cfg(any(test, feature = "test-support"))]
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
                #[cfg(any(test, feature = "test-support"))]
                probe(state, "worktreeJournalCompletion");
                service
                    .journal
                    .complete(&device, &request_id, status, outcome)
            });
            match (result, retired) {
                (Ok(_), Some(receipt)) => response(200, serde_json::json!({ "receipt": receipt })),
                (Ok(record), None) => replay(record),
                (Err(code), _) => failure(&code, &request_id),
            }
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RestoreWorktreeRequest {
    workspace_id: String,
    receipt_id: String,
}

/// Moves a retired worktree back. The receipt id only selects a row of the owner's custody store;
/// every path comes from that row.
pub async fn restore_worktree(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    execute(
        state,
        headers,
        true,
        id.clone(),
        move |state, headers, context| {
            let result = crate::worktree::git::with_git_budget(budget(context), || {
                authorize(state, headers)?;
                let payload: RestoreWorktreeRequest =
                    serde_json::from_slice(&body).map_err(|_| "INVALID_REQUEST")?;
                let workspace = payload.workspace_id;
                let service = &state
                    .machine_services
                    .as_ref()
                    .expect("services")
                    .workspaces;
                let gate = service.worktree_gate(&workspace);
                let _gate = gate.try_write_until(context.deadline).ok_or("TIMEOUT")?;
                context.check()?;
                let manager = service.worktree_manager(&workspace, false)?;
                let receipt = manager
                    .retired_worktrees()
                    .map_err(domain)?
                    .into_iter()
                    .find(|row| row.id == payload.receipt_id)
                    .ok_or("WORKTREE_NOT_FOUND")?;
                authorize(state, headers)?;
                manager
                    .restore_retired_worktree(&receipt.id)
                    .map_err(domain)?;
                let row = rows(&workspace, &manager)?
                    .into_iter()
                    .find(|row| std::path::Path::new(&row.path) == receipt.original_path)
                    .ok_or("OPERATION_OUTCOME_UNKNOWN")?;
                commit_legacy_revision(service, &workspace, false, context.deadline, &row)
            });
            match result {
                Ok(()) => response(200, serde_json::json!({ "restored": true })),
                Err(code) => failure(&code, &id),
            }
        },
    )
    .await
}

/// The fields of the hub's lifecycle `apply` body; nothing else (no supervisor id) passes through.
#[derive(Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LaneActionRequest {
    worktree_key: String,
    workspace_id: String,
    path: String,
    action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pinned: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    until: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_revision: Option<i64>,
}

pub async fn lane_action(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    // The same Machine Control admission as worktree create and delete.
    let _admission = match admit(state, headers, true, &id).await {
        Ok(admission) => admission,
        Err(refusal) => return refusal.into(),
    };
    let payload = match serde_json::from_slice::<LaneActionRequest>(&body) {
        Ok(payload) => serde_json::to_value(payload).expect("lane action serializes"),
        Err(_) => return failure("INVALID_REQUEST", &id),
    };
    match crate::supervisor_bridge::supervisor_gateway_bridge()
        .lane_lifecycle_apply(payload)
        .await
    {
        Ok((status, value)) => response(status, value),
        Err(cause) => {
            tracing::warn!(%cause, "lane lifecycle write failed");
            failure("CAPABILITY_UNAVAILABLE", &id)
        }
    }
}

/// The gateway's half of a Reset Agent State, after the daemon released what it observed: the
/// outcome is acknowledged and, for this daemon's own terminal, the provider session id goes.
/// A role pane keeps both (`AgentStateReset::RolePane`).
pub fn finish_agent_state_reset(
    state: &RemoteGatewayState,
    session_id: &str,
    reset: crate::machine_backend::AgentStateReset,
) {
    use crate::machine_backend::AgentStateReset;
    match reset {
        AgentStateReset::RolePane => {}
        AgentStateReset::Peer => {
            state.agent_events.acknowledge(session_id);
        }
        AgentStateReset::Local => {
            state.agent_events.acknowledge(session_id);
            state.agent_events.set_provider_session_id(session_id, None);
        }
    }
}

/// Desktop's Reset Agent State for one terminal on this computer.
pub async fn reset_agent_state(
    State(state): State<Arc<RemoteGatewayState>>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    let _admission = match admit(state.clone(), headers, true, &id).await {
        Ok(admission) => admission,
        Err(refusal) => return refusal.into(),
    };
    let sessions = &state.machine_services.as_ref().expect("admitted").sessions;
    match sessions.reset_agent_state(&session_id).await {
        Ok(reset) => {
            finish_agent_state_reset(&state, &session_id, reset);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(cause) => {
            tracing::warn!(%cause, "agent state reset failed");
            failure("MACHINE_SERVICE_UNAVAILABLE", &id)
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

#[cfg(test)]
mod named_rows_tests {
    use super::*;
    use crate::worktree::run_git;
    use ferryx_foundation::worktree_naming::worktree_layout_key;

    /// Clients take an identity for the name of the layout document, so only the worktree that has
    /// `wt:<slug>` may get one.
    #[test]
    fn only_the_folder_that_owns_a_slug_is_listed_under_it() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init", "--quiet"]).unwrap();
        let (name, email) = ("user.name=T", "user.email=t@example.invalid");
        let commit = ["commit", "--allow-empty", "-m", "base"];
        run_git(&repo, &[&["-c", name, "-c", email], &commit[..]].concat()).unwrap();
        let manager = WorktreeManager::new(&repo)
            .with_settings_path(Some(temp.path().join("worktree-settings.json")));
        for (folder, slug) in [
            (".ferryx-worktrees/old/feat", "feat"),
            (".orca-worktrees/wt-feat", "feat"),
            ("side/feat", "feat"),
            (".ferryx-worktrees/ws/feat", "feat"),
            (".ferryx-worktrees/ws/fix/login", "fix/login"),
        ] {
            let path = manager.repo_root().join(folder);
            let git_path = crate::worktree::git::strip_verbatim_prefix(path.to_str().unwrap());
            // On the branch of the project's own worktree with that slug, wherever it is.
            let branch = format!("ferryx/ws/{slug}");
            let add = ["worktree", "add", "--quiet", "-B", &branch, &git_path];
            run_git(manager.repo_root(), &add).unwrap();
            let rows = rows("ws", &manager).unwrap();
            assert_eq!(rows.len(), 2, "{rows:?}");
            let named = rows.iter().find_map(|row| row.identity.as_ref());
            let is_own = folder.starts_with(".ferryx-worktrees/ws/");
            let expected = is_own.then(|| slug.to_owned());
            assert_eq!(named.map(|named| named.slug.clone()), expected, "{folder}");
            // A slug that no key can hold is not taken for a name by any side.
            if is_own && !slug.contains('/') {
                let key = worktree_layout_key(&rows[1].path, "ws");
                assert_eq!(key, format!("wt:{slug}"));
            }
            let remove = ["worktree", "remove", "--force", &git_path];
            run_git(manager.repo_root(), &remove).unwrap();
        }
    }
}
