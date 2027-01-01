//! Workspace state snapshot, attention rollup and live session listing.

use super::*;
use crate::remote::auth::DeviceInfo;

/// Canonicalize a filesystem path for comparison purposes. When the path itself
/// doesn't exist (e.g. a session whose worktree was deleted after the session was
/// spawned), canonicalizes the nearest existing ancestor instead and re-appends
/// the missing tail, so the result still resolves symlinks (notably macOS's
/// `/var` -> `/private/var`) in the part of the path that *does* exist. This
/// keeps `starts_with` comparisons against a canonical repo root correct even for
/// non-existent paths, rather than silently falling back to a raw path that may
/// use a different symlink alias than the canonical root it's compared against.
pub fn canonicalize_or_raw(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let mut missing_tail = Vec::new();
    let mut ancestor = path;
    while let Some(parent) = ancestor.parent() {
        missing_tail.push(ancestor.file_name());
        ancestor = parent;
        if let Ok(canonical_ancestor) = std::fs::canonicalize(ancestor) {
            let mut resolved = canonical_ancestor;
            for component in missing_tail.into_iter().rev().flatten() {
                resolved.push(component);
            }
            return resolved;
        }
    }
    path.to_path_buf()
}

#[derive(Debug, Clone)]
pub struct WorkspaceSnapshot {
    pub workspace_id: String,
    /// Canonicalized repo root (the manager's root is already canonical at
    /// construction time, but we re-derive defensively in case the directory
    /// was removed or replaced by a symlink after registration).
    pub root: PathBuf,
    pub worktrees: Vec<crate::worktree::Worktree>,
}

/// Cached snapshot of the workspace registry's contents. Cached across requests
/// to avoid repeated `git worktree list` subprocess invocations during remote
/// state polling and terminal switching.
#[derive(Debug, Clone)]
pub struct WorkspaceSnapshotCache {
    pub workspaces: Vec<WorkspaceSnapshot>,
}

pub fn activity_rank(state: &str) -> u8 {
    match ferryx_core::protocol_kernels::sanitize_activity_state(state) {
        Some("waiting") => 3,
        Some("done") => 2,
        Some("working") => 1,
        _ => 0,
    }
}

pub fn compute_attention_rollup<'a>(states: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut best_rank = 0u8;
    for s in states {
        let rank = activity_rank(s);
        if rank > best_rank {
            best_rank = rank;
        }
    }
    match best_rank {
        3 => Some("waiting".to_string()),
        2 => Some("done".to_string()),
        1 => Some("working".to_string()),
        _ => None,
    }
}

pub fn worktree_matches_selection(
    workspace_id: &str,
    wt_slug: Option<&str>,
    wt_label: Option<&str>,
    sel: &RemoteActiveDesktopSelection,
) -> bool {
    let sel_ws = sel.workspace_id.as_deref();
    if sel_ws.is_some() && sel_ws != Some(workspace_id) {
        return false;
    }
    if let Some(target_slug) = sel.worktree_slug.as_deref() {
        wt_slug == Some(target_slug)
    } else if wt_slug.is_some() {
        false
    } else if let (Some(target_label), Some(label)) = (sel.worktree_label.as_deref(), wt_label) {
        target_label == label
    } else {
        true
    }
}

pub fn compute_worktree_attention(
    workspace_id: &str,
    wt_slug: Option<&str>,
    wt_label: Option<&str>,
    selection: Option<&RemoteActiveDesktopSelection>,
) -> Option<String> {
    let sel = selection?;
    if let Some(entry) = sel.attention_inventory.iter().find(|entry| {
        entry.workspace_id == workspace_id
            && entry.worktree_slug.as_deref() == wt_slug
            && (wt_slug.is_some() || entry.worktree_label.as_deref() == wt_label)
    }) {
        return compute_attention_rollup(entry.state.as_deref());
    }
    if !worktree_matches_selection(workspace_id, wt_slug, wt_label, sel) {
        return None;
    }
    compute_attention_rollup(
        sel.terminal_tabs
            .iter()
            .filter_map(|tab| tab.activity_state.as_deref()),
    )
}

impl WorkspaceSnapshotCache {
    /// `previous` supplies the rows of a workspace that cannot be listed now.
    pub fn build(registry: &crate::worktree::WorkspaceRegistry, previous: Option<&Self>) -> Self {
        let snapshot = |workspace_id: &str, mgr: &crate::worktree::WorktreeManager| {
            let root = canonicalize_or_raw(mgr.repo_root());
            let worktrees = mgr.list_worktrees().unwrap_or_else(|error| {
                tracing::warn!(workspace_id, %error, "Could not list the worktrees of a workspace");
                previous
                    .into_iter()
                    .flat_map(|cache| &cache.workspaces)
                    .find(|known| known.workspace_id == workspace_id && known.root == root)
                    .map(|known| known.worktrees.clone())
                    .unwrap_or_default()
            });
            WorkspaceSnapshot {
                workspace_id: workspace_id.to_owned(),
                root,
                worktrees,
            }
        };
        let mut entries: Vec<_> = registry
            .list()
            .into_iter()
            .filter(|(id, _)| !crate::worktree::is_internal_workspace_id(id))
            .collect();
        // Deterministic order: `WorkspaceRegistry::list` iterates a `HashMap`, whose
        // order is unspecified and can vary between calls.
        entries.sort_by(|(a, _), (b, _)| a.cmp(b));
        if entries.len() <= 1 {
            let workspaces = entries
                .iter()
                .map(|(workspace_id, mgr)| snapshot(workspace_id, mgr))
                .collect();
            return Self { workspaces };
        }

        const MAX_WORKTREE_SCAN_WORKERS: usize = 6;
        let worker_count = entries.len().min(MAX_WORKTREE_SCAN_WORKERS);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let slots: Vec<std::sync::Mutex<Option<WorkspaceSnapshot>>> = (0..entries.len())
            .map(|_| std::sync::Mutex::new(None))
            .collect();
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| loop {
                    let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if idx >= entries.len() {
                        break;
                    }
                    let (ref workspace_id, ref mgr) = entries[idx];
                    let listed = snapshot(workspace_id, mgr);
                    *slots[idx]
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(listed);
                });
            }
        });
        let workspaces = slots
            .into_iter()
            .filter_map(|slot| slot.into_inner().unwrap_or_else(|p| p.into_inner()))
            .collect();
        Self { workspaces }
    }

    pub fn projects(
        &self,
        selection: Option<&RemoteActiveDesktopSelection>,
    ) -> Vec<RemoteProjectInfo> {
        self.workspaces
            .iter()
            .map(|w| RemoteProjectInfo {
                workspace_id: w.workspace_id.clone(),
                host_label: None,
                worktrees: w
                    .worktrees
                    .iter()
                    .map(|worktree| {
                        let slug = worktree.orca_info().map(|info| info.slug);
                        let label = worktree.branch_short_name().map(str::to_string);
                        let attention = compute_worktree_attention(
                            &w.workspace_id,
                            slug.as_deref(),
                            label.as_deref(),
                            selection,
                        );
                        RemoteWorktreeInfo {
                            worktree_slug: slug,
                            worktree_label: label,
                            attention,
                        }
                    })
                    .collect(),
            })
            .collect()
    }

    /// Previously listed worktrees for `workspace_id`, if registered. Reuses the
    /// snapshot captured at cache-build time instead of re-listing from disk.
    pub fn worktrees_for(
        &self,
        workspace_id: &str,
        selection: Option<&RemoteActiveDesktopSelection>,
    ) -> Vec<RemoteWorktreeInfo> {
        self.workspaces
            .iter()
            .find(|w| w.workspace_id == workspace_id)
            .map(|workspace| {
                workspace
                    .worktrees
                    .iter()
                    .map(|worktree| {
                        let slug = worktree.orca_info().map(|info| info.slug);
                        let label = worktree.branch_short_name().map(str::to_string);
                        let attention = compute_worktree_attention(
                            workspace_id,
                            slug.as_deref(),
                            label.as_deref(),
                            selection,
                        );
                        RemoteWorktreeInfo {
                            worktree_slug: slug,
                            worktree_label: label,
                            attention,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Resolve `(workspace_id, worktree_label)` for a terminal session from the
    /// worktree path that owns it. Degrades gracefully: unmatched paths yield a
    /// best-effort label derived from the path itself, missing paths yield `None`.
    pub fn derive_session_metadata(
        &self,
        worktree_path: Option<&Path>,
    ) -> (Option<String>, Option<String>) {
        let Some(path) = worktree_path else {
            return (None, None);
        };
        let canonical = canonicalize_or_raw(path);
        for workspace in &self.workspaces {
            if !canonical.starts_with(&workspace.root) {
                continue;
            }
            let label = workspace
                .worktrees
                .iter()
                .find(|wt| wt.path == path || wt.path == canonical)
                .and_then(|wt| wt.branch_short_name().map(str::to_string))
                .or_else(|| relative_label(&workspace.root, &canonical));
            return (Some(workspace.workspace_id.clone()), label);
        }
        (
            None,
            path.file_name().map(|f| f.to_string_lossy().into_owned()),
        )
    }
}

/// Best-effort, non-panicking label for a path that lives under `root` but isn't a
/// listed git worktree (e.g. an ad-hoc subdirectory terminal). Prefers the path
/// relative to the workspace root so nested/ad-hoc sessions get an informative,
/// collision-resistant label instead of a bare directory name; falls back to the
/// root's own directory name when the path *is* the root.
pub fn relative_label(root: &Path, canonical: &Path) -> Option<String> {
    if let Ok(rel) = canonical.strip_prefix(root) {
        if !rel.as_os_str().is_empty() {
            return Some(
                rel.to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/"),
            );
        }
    }
    canonical
        .file_name()
        .or_else(|| root.file_name())
        .map(|f| f.to_string_lossy().into_owned())
}

/// The desktop's own tab label for a session, so the phone names a session exactly as the desktop
/// does. `None` when the session is not a desktop tab: the phone then numbers the rows itself,
/// which keeps sessions in one project distinguishable (a directory name would repeat on every row).
pub fn desktop_tab_title(
    session_id: &str,
    active: Option<&RemoteActiveDesktopSelection>,
) -> Option<String> {
    active.and_then(|selection| {
        selection
            .terminal_tabs
            .iter()
            .find(|tab| tab.session_id.as_deref() == Some(session_id))
            .map(|tab| tab.label.trim().to_string())
            .filter(|label| !label.is_empty())
    })
}

/// Whether an SSH runtime state still owns a live target.
///
/// `Connected` is live, and `Reconnecting` is the same target between redials: the helper keeps
/// the session and its output, only the link is being re-established. `Disconnected` lost the
/// transport and `Expired` ended the target. This mirrors daemon admission
/// (`session_service::ssh_transport_is_live`), so the inventory and the input gate can never
/// disagree about the same runtime.
pub fn ssh_runtime_is_live(state: crate::terminal::remote::RemoteConnectionState) -> bool {
    matches!(
        state,
        crate::terminal::remote::RemoteConnectionState::Connected
            | crate::terminal::remote::RemoteConnectionState::Reconnecting
    )
}

pub async fn get_active_running_sessions(
    state: &RemoteGatewayState,
    cache: &WorkspaceSnapshotCache,
    ssh_projects: &[crate::ssh::projects::RemoteProject],
) -> Vec<RemoteTerminalSession> {
    let active = state.active_selection.read().clone();
    let mut sessions = Vec::new();

    let backend_ids = state.session_backend.list_sessions().await;
    let backend_probes: Vec<_> = futures_util::stream::iter(backend_ids)
        .map(|session_id| async move {
            if let Some(services) = &state.machine_services {
                if !services.sessions.shown_to_people(&session_id) {
                    return None;
                }
                match services.sessions.machine_only_async(&session_id).await {
                    Ok(false) => {}
                    Ok(true) | Err(_) => return None,
                }
            }
            let details = state
                .session_backend
                .describe_session(&session_id)
                .await
                .ok()?;
            if !details.running {
                return None;
            }
            Some((session_id, details))
        })
        .buffered(8)
        .collect()
        .await;

    for (session_id, details) in backend_probes.into_iter().flatten() {
        if let Some(id) = details
            .workspace_id
            .as_deref()
            .filter(|id| crate::ssh::projects::is_remote(id))
        {
            if let Some(project) = ssh_projects
                .iter()
                .find(|project| project.workspace_id == id)
            {
                sessions.push(RemoteTerminalSession {
                    title: desktop_tab_title(&session_id, active.as_ref()),
                    session_id: details.session_id,
                    workspace_id: Some(id.to_owned()),
                    worktree_label: Some(crate::remote::ssh::label(project)),
                    running: true,
                });
            }
            continue;
        }
        let selected = active
            .as_ref()
            .filter(|selection| selection.session_id.as_deref() == Some(session_id.as_str()));
        let (derived_ws, derived_label) =
            cache.derive_session_metadata(details.worktree_path.as_deref());
        let workspace_id = derived_ws
            .or(details.workspace_id)
            .or_else(|| selected.and_then(|selection| selection.workspace_id.clone()))
            .or_else(|| {
                if active.is_none() {
                    Some("default".to_string())
                } else {
                    None
                }
            });
        // Sessions are listed for authenticated remote callers regardless of
        // desktop active selection; `active_selection` only supplies extra
        // label metadata when it matches this session, it never filters.
        let worktree_label = derived_label
            .or(details.worktree_label)
            .or_else(|| {
                selected.and_then(|selection| {
                    selection
                        .worktree_slug
                        .clone()
                        .or_else(|| selection.worktree_label.clone())
                })
            })
            .or_else(|| {
                if active.is_none() {
                    Some("default".to_string())
                } else {
                    None
                }
            });
        // Without a desktop connection there are no tab labels; keep the historical "Terminal".
        let title = desktop_tab_title(&session_id, active.as_ref())
            .or_else(|| active.is_none().then(|| "Terminal".to_string()));
        sessions.push(RemoteTerminalSession {
            session_id: details.session_id,
            title,
            workspace_id,
            worktree_label,
            running: true,
        });
    }

    let existing_ids: std::collections::HashSet<&str> =
        sessions.iter().map(|s| s.session_id.as_str()).collect();
    let terminal_ids: Vec<String> = state
        .terminal_service
        .list_sessions()
        .into_iter()
        .filter(|session_id| !existing_ids.contains(session_id.as_str()))
        .collect();
    drop(existing_ids);
    let visible_terminal_ids: Vec<_> = futures_util::stream::iter(terminal_ids)
        .map(|session_id| async move {
            if let Some(services) = &state.machine_services {
                if !services.sessions.shown_to_people(&session_id) {
                    return None;
                }
                match services.sessions.machine_only_async(&session_id).await {
                    Ok(false) => {}
                    Ok(true) | Err(_) => return None,
                }
            }
            Some(session_id)
        })
        .buffered(8)
        .collect()
        .await;

    for session_id in visible_terminal_ids.into_iter().flatten() {
        if sessions.iter().any(|s| s.session_id == session_id) {
            continue;
        }
        // Security: a live SSH runtime stays listed for every desktop selection; the
        // selection supplies labels, never visibility. Local PTYs keep the historical
        // desktop-absent backfill, and paired sessions own no runtime entry here.
        let remote_details = state.terminal_service.remote().details(&session_id);
        // `Reconnecting` is the same target between redials: the helper keeps the session
        // and its output, only the link is being re-established, and daemon admission
        // (`ssh_transport_is_live`) already accepts it. Listing must use that same
        // predicate, or a restored session is invisible until its first redial succeeds.
        let is_live_remote = remote_details
            .as_ref()
            .is_some_and(|details| ssh_runtime_is_live(details.state));
        let is_live_local_pty =
            state
                .terminal_service
                .get_session(&session_id)
                .is_some_and(|session| {
                    matches!(
                        session.state(),
                        crate::terminal::PtySessionState::Running
                            | crate::terminal::PtySessionState::Starting
                    )
                });

        if !(is_live_remote || active.is_none() && is_live_local_pty) {
            continue;
        }

        // Security: an SSH session keeps its project identity, and an SSH project missing from
        // the enabled inventory stays hidden here, exactly as the backend loop above hides it.
        let ssh_project = remote_details.as_ref().and_then(|details| {
            let project_id = details.descriptor.config.project_id.as_str();
            crate::ssh::projects::is_remote(project_id).then(|| {
                (
                    project_id,
                    ssh_projects
                        .iter()
                        .find(|project| project.workspace_id == project_id),
                )
            })
        });
        let (workspace_id, worktree_label) = match ssh_project {
            Some((project_id, Some(project))) => (
                Some(project_id.to_string()),
                Some(crate::remote::ssh::label(project)),
            ),
            Some((_, None)) => continue,
            None => {
                let worktree_path = state
                    .terminal_service
                    .get_session(&session_id)
                    .and_then(|s| s.worktree_path())
                    .or_else(|| {
                        remote_details
                            .as_ref()
                            .map(|d| PathBuf::from(&d.descriptor.config.project_path))
                    });
                let (derived_ws, derived_label) =
                    cache.derive_session_metadata(worktree_path.as_deref());
                (
                    derived_ws.or_else(|| Some("default".to_string())),
                    derived_label.or_else(|| Some("default".to_string())),
                )
            }
        };

        let title = Some(
            desktop_tab_title(&session_id, active.as_ref())
                .unwrap_or_else(|| "Terminal".to_string()),
        );
        sessions.push(RemoteTerminalSession {
            session_id,
            title,
            workspace_id,
            worktree_label,
            running: true,
        });
    }

    sessions.sort_by(|left, right| left.session_id.cmp(&right.session_id));
    sessions
}

/// A published desktop flag must not mark a backend the registry still has running as exited.
pub async fn published_session_is_registry_live(
    state: &RemoteGatewayState,
    session_id: &str,
) -> bool {
    if let Ok(details) = state.session_backend.describe_session(session_id).await {
        if details.running {
            return true;
        }
    }
    if let Some(session) = state.terminal_service.get_session(session_id) {
        if matches!(
            session.state(),
            crate::terminal::PtySessionState::Running | crate::terminal::PtySessionState::Starting
        ) {
            return true;
        }
    }
    if let Some(details) = state.terminal_service.remote().details(session_id) {
        // Same live-transport predicate as the session list: a redialing SSH session still
        // owns a running target, so its desktop `running: false` is staleness, not an exit.
        if ssh_runtime_is_live(details.state) {
            return true;
        }
    }
    false
}

/// Which panes a caller of the legacy routes may discover. A Mirror credential sees what its
/// grant covers (the rule that admits an attach, whatever the desktop views); Machine callers
/// see local panes here, and everything else through the Machine projection.
/// The workspace a session belongs to, named as the session list names it, so that a
/// workspace grant covers exactly what the list shows under it: an SSH pane belongs to its
/// project, a local pane to the workspace holding its directory, and any other to "default".
pub async fn session_workspace(state: &Arc<RemoteGatewayState>, session_id: &str) -> String {
    if let Some(project) = state
        .terminal_service
        .remote()
        .details(session_id)
        .map(|details| details.descriptor.config.project_id)
        .filter(|id| crate::ssh::projects::is_remote(id))
    {
        return project;
    }
    let details = state
        .session_backend
        .describe_session(session_id)
        .await
        .ok();
    let directory = details
        .as_ref()
        .and_then(|details| details.worktree_path.as_deref());
    let derived = match state.workspace_snapshot().await {
        Ok(cache) => cache.derive_session_metadata(directory).0,
        Err(_) => None,
    };
    derived
        .or_else(|| details.and_then(|details| details.workspace_id))
        .unwrap_or_else(|| "default".to_string())
}

pub fn mirror_lists_session(
    state: &RemoteGatewayState,
    device: &DeviceInfo,
    id: &str,
    workspace_id: Option<&str>,
) -> bool {
    let id = parse_host_scoped_session_id(id).map_or(id, |(_, raw)| raw);
    if !state.grant_scoped(device) {
        return state.terminal_service.remote().details(id).is_none()
            && !state.terminal_service.paired().contains(id);
    }
    state.session_exposed_to_device(&device.id, workspace_id.unwrap_or("default"), id)
}

/// Reduces a desktop selection to what a scoped device's grant covers: its tabs, focused session
/// and session attention by the attach rule, and the attention rollups by workspace.
pub fn retain_granted_selection(
    state: &RemoteGatewayState,
    device: &DeviceInfo,
    selection: &mut RemoteActiveDesktopSelection,
) {
    let workspace = selection.workspace_id.clone();
    let lists = |id: &str| mirror_lists_session(state, device, id, workspace.as_deref());
    // A tab naming no session is only as visible as the selected workspace.
    let workspace_granted = grant_covers_workspace(state, device, workspace.as_deref());
    selection
        .terminal_tabs
        .retain(|tab| tab.session_id.as_deref().map_or(workspace_granted, lists));
    selection.session_attention.retain(|entry| {
        mirror_lists_session(
            state,
            device,
            &entry.backend_session_id,
            Some(&entry.workspace_id),
        )
    });
    selection
        .attention_inventory
        .retain(|item| grant_covers_workspace(state, device, Some(&item.workspace_id)));
    if selection
        .session_id
        .as_deref()
        .is_some_and(|sid| !lists(sid))
    {
        selection.session_id = None;
        selection.tab_id = None;
    }
}

/// Whether the device's grant covers the workspace itself, not only single sessions in it.
pub fn grant_covers_workspace(
    state: &RemoteGatewayState,
    device: &DeviceInfo,
    workspace_id: Option<&str>,
) -> bool {
    let workspace_id = workspace_id.unwrap_or("default");
    state
        .device_grants
        .grant_for(&device.id)
        .is_some_and(|grant| {
            grant.admits(
                workspace_id,
                None,
                crate::ssh::projects::is_remote(workspace_id),
            )
        })
}

pub async fn list_legacy_sessions(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<RemoteTerminalSession>>, (StatusCode, String)> {
    let device = authenticate_bearer(&state, &headers).await?;

    let cache = state
        .workspace_snapshot()
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error))?;
    let ssh_projects = crate::remote::ssh::projects(&state).await.map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "SSH inventory unavailable".into(),
        )
    })?;
    let mut sessions = get_active_running_sessions(&state, &cache, &ssh_projects).await;
    sessions.retain(|row| {
        mirror_lists_session(
            &state,
            &device,
            &row.session_id,
            row.workspace_id.as_deref(),
        )
    });
    Ok(Json(sessions))
}

pub async fn get_workspace_state(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Json<RemoteWorkspaceState>, (StatusCode, String)> {
    let device = authenticate_bearer(&state, &headers).await?;

    let cache = state
        .workspace_snapshot()
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error))?;

    let ssh_projects = crate::remote::ssh::labeled_projects(&state)
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "SSH inventory unavailable".into(),
            )
        })?;
    let active_selection = state.selection_for_device(&device.id).filter(|selection| {
        selection.workspace_id.as_deref().is_none_or(|id| {
            !crate::ssh::projects::is_remote(id)
                || ssh_projects
                    .iter()
                    .any(|(project, _)| project.workspace_id == id)
        })
    });
    let active_selection_for_epoch = active_selection.clone();
    let mut projects = cache.projects(active_selection.as_ref());
    projects.extend(
        ssh_projects
            .iter()
            .map(|(project, host_label)| RemoteProjectInfo {
                workspace_id: project.workspace_id.clone(),
                worktrees: vec![RemoteWorktreeInfo {
                    worktree_slug: None,
                    worktree_label: Some(crate::remote::ssh::label(project)),
                    attention: None,
                }],
                host_label: host_label.clone(),
            }),
    );
    let mut active_ws = active_selection
        .as_ref()
        .and_then(|sel| sel.workspace_id.clone())
        .filter(|id| !id.is_empty())
        .or_else(|| projects.first().map(|p| p.workspace_id.clone()))
        .unwrap_or_else(|| "default".into());
    let mut active_context = active_selection
        .clone()
        .unwrap_or(RemoteActiveDesktopSelection {
            workspace_id: Some(active_ws.clone()),
            attention_inventory: Vec::new(),
            session_attention: Vec::new(),
            worktree_slug: None,
            worktree_label: None,
            session_id: None,
            tab_id: None,
            terminal_tabs: Vec::new(),
        });

    if device.access_scope == DeviceAccessScope::Machine && state.grant_scoped(&device) {
        retain_granted_selection(&state, &device, &mut active_context);
    }
    if device.access_scope != DeviceAccessScope::Machine {
        // The focused session becomes an inventory row below, so the grant filters it too.
        retain_granted_selection(&state, &device, &mut active_context);
        if let Some(services) = state.machine_services.as_ref() {
            if let Some(ref sid) = active_context.session_id {
                if !matches!(services.sessions.machine_only_async(sid).await, Ok(false)) {
                    active_context.session_id = None;
                    active_context.tab_id = None;
                }
            }
            let mut filtered_tabs = Vec::new();
            for tab in active_context.terminal_tabs {
                let is_desktop = match tab.session_id.as_deref() {
                    Some(sid) => {
                        matches!(services.sessions.machine_only_async(sid).await, Ok(false))
                    }
                    None => true,
                };
                if is_desktop {
                    filtered_tabs.push(tab);
                }
            }
            active_context.terminal_tabs = filtered_tabs;
            let mut filtered_attention = Vec::new();
            for entry in active_context.session_attention {
                if matches!(
                    services
                        .sessions
                        .machine_only_async(&entry.backend_session_id)
                        .await,
                    Ok(false)
                ) {
                    filtered_attention.push(entry);
                }
            }
            active_context.session_attention = filtered_attention;
            let svc_for_cat = Arc::clone(services);
            let machine_catalog = ferryx_foundation::blocking::run_blocking(move || {
                svc_for_cat
                    .workspaces
                    .catalog()
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)
            })
            .await;
            match machine_catalog {
                Ok(catalog) => {
                    active_context
                        .attention_inventory
                        .retain(|item| !catalog.workspaces.contains_key(&item.workspace_id));
                    active_context
                        .session_attention
                        .retain(|item| !catalog.workspaces.contains_key(&item.workspace_id));
                    if let Some(ref ws) = active_context.workspace_id {
                        if catalog.workspaces.contains_key(ws) {
                            active_context.workspace_id = None;
                            active_context.worktree_slug = None;
                            active_context.worktree_label = None;
                        }
                    }
                }
                Err(_) => {
                    active_context.attention_inventory.clear();
                    active_context.session_attention.clear();
                    active_context.workspace_id = None;
                    active_context.worktree_slug = None;
                    active_context.worktree_label = None;
                }
            }
        }
    }

    if let Some(services) = state.machine_services.as_ref() {
        for tab in active_context.terminal_tabs.iter_mut() {
            let Some(session_id) = tab.session_id.as_deref() else {
                continue;
            };
            if session_id.starts_with("standby:") {
                continue;
            }
            if tab.activity_state.is_none() {
                tab.activity_state = services.sessions.session_activity_state(session_id);
            }
            // The desktop names a pane's agent only once its activity says so; the daemon
            // already knows it from the process table. The phone's chat needs that name to read
            // the agent's transcript, so an unnamed live pane takes the daemon's, and a name the
            // daemon saw exit is dropped rather than left to show a stopped agent as running.
            if services.sessions.session_agent_released(session_id) {
                tab.agent_type = None;
            } else if tab.agent_type.is_none() && tab.running != Some(false) {
                tab.agent_type = services.sessions.session_agent_type(session_id);
            }
        }
    }

    if state.active_selection.read().is_none() {
        let shown = |sid: &String| {
            state
                .machine_services
                .as_ref()
                .is_none_or(|services| services.sessions.shown_to_people(sid))
        };
        let raw_backend_sessions: Vec<String> = state
            .session_backend
            .list_sessions()
            .await
            .into_iter()
            .filter(shown)
            .collect();
        let raw_terminal_sessions: Vec<String> = state
            .terminal_service
            .list_sessions()
            .into_iter()
            .filter(shown)
            .collect();
        let raw_backend_empty = raw_backend_sessions.is_empty();
        let raw_terminal_empty = raw_terminal_sessions.is_empty();

        let state_ref = &state;
        let device_ref = &device;
        let mirror = device.access_scope == DeviceAccessScope::Mirror;
        let backend_sessions: Vec<String> = if !state.grant_scoped(&device) {
            raw_backend_sessions
        } else {
            futures_util::stream::iter(raw_backend_sessions)
                .map(|sid| async move {
                    let workspace = state_ref
                        .session_backend
                        .describe_session(&sid)
                        .await
                        .ok()
                        .and_then(|details| details.workspace_id);
                    if !mirror_lists_session(state_ref, device_ref, &sid, workspace.as_deref()) {
                        return None;
                    }
                    if let Some(services) = state_ref.machine_services.as_ref().filter(|_| mirror) {
                        if !matches!(services.sessions.machine_only_async(&sid).await, Ok(false)) {
                            return None;
                        }
                    }
                    Some(sid)
                })
                .buffered(8)
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .flatten()
                .collect()
        };
        let terminal_sessions: Vec<String> = if !state.grant_scoped(&device) {
            raw_terminal_sessions
        } else {
            let candidates: Vec<String> = raw_terminal_sessions
                .into_iter()
                .filter(|sid| mirror_lists_session(state_ref, device_ref, sid, None))
                .collect();
            futures_util::stream::iter(candidates)
                .map(|sid| async move {
                    if let Some(services) = state_ref.machine_services.as_ref().filter(|_| mirror) {
                        if !matches!(services.sessions.machine_only_async(&sid).await, Ok(false)) {
                            return None;
                        }
                    }
                    Some(sid)
                })
                .buffered(8)
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .flatten()
                .collect()
        };
        let mut live_session_id = {
            let probes = futures_util::stream::iter(backend_sessions.iter().cloned())
                .map(|sid| async move {
                    let running = state_ref
                        .session_backend
                        .describe_session(&sid)
                        .await
                        .is_ok_and(|details| details.running);
                    if running {
                        Some(sid)
                    } else {
                        None
                    }
                })
                .buffered(8);
            tokio::pin!(probes);
            let mut found = None;
            while let Some(probe) = probes.next().await {
                if let Some(sid) = probe {
                    found = Some(sid);
                    break;
                }
            }
            found
        };
        if live_session_id.is_none() {
            for sid in &terminal_sessions {
                if let Some(session) = state.terminal_service.get_session(sid) {
                    if matches!(
                        session.state(),
                        crate::terminal::PtySessionState::Running
                            | crate::terminal::PtySessionState::Starting
                    ) {
                        live_session_id = Some(sid.clone());
                        break;
                    }
                }
            }
        }
        if live_session_id.is_none() && !backend_sessions.is_empty() {
            live_session_id = backend_sessions.first().cloned();
        }
        if live_session_id.is_none() {
            if let Some(sid) = terminal_sessions.first() {
                live_session_id = Some(sid.clone());
            }
        }

        if let Some(session_id) = live_session_id {
            if active_context.session_id.is_none() {
                active_context.session_id = Some(session_id.clone());
                let activity_state = state
                    .machine_services
                    .as_ref()
                    .and_then(|ms| ms.sessions.session_activity_state(&session_id));
                active_context.terminal_tabs = vec![RemoteTerminalTabInfo {
                    id: session_id.clone(),
                    label: "Terminal".to_string(),
                    session_id: Some(session_id),
                    activity_state,
                    ..Default::default()
                }];
            }
        } else if raw_backend_empty && raw_terminal_empty {
            if let Ok((session_id, _)) = state.terminal_service.spawn_shell(80, 24) {
                tracing::info!(
                    "Auto-spawned default shell session {session_id} for headless remote gateway"
                );
                active_context.session_id = Some(session_id.clone());
                let activity_state = state
                    .machine_services
                    .as_ref()
                    .and_then(|ms| ms.sessions.session_activity_state(&session_id));
                active_context.terminal_tabs = vec![RemoteTerminalTabInfo {
                    id: session_id,
                    label: "Terminal".to_string(),
                    session_id: active_context.session_id.clone(),
                    activity_state,
                    ..Default::default()
                }];
            }
        }
    }

    let worktrees = cache.worktrees_for(&active_ws, active_selection.as_ref());
    let ssh_rows: Vec<_> = ssh_projects
        .iter()
        .map(|(project, _)| project.clone())
        .collect();
    for tab in active_context.terminal_tabs.iter_mut() {
        let Some(session_id) = tab.session_id.clone() else {
            continue;
        };
        if tab.running == Some(false)
            && published_session_is_registry_live(&state, &session_id).await
        {
            tab.running = None;
        }
    }
    let mut sessions = get_active_running_sessions(&state, &cache, &ssh_rows).await;
    if state.grant_scoped(&device) {
        sessions.retain(|row| {
            mirror_lists_session(
                &state,
                &device,
                &row.session_id,
                row.workspace_id.as_deref(),
            )
        });
    }

    if let Some(ref session_id) = active_context.session_id {
        if let Some(s) = sessions.iter_mut().find(|s| &s.session_id == session_id) {
            if s.title.is_none() {
                s.title = Some("Terminal".to_string());
            }
            if s.workspace_id.is_none() || s.workspace_id.as_deref() == Some("default") {
                s.workspace_id = Some(active_ws.clone());
            } else if active_selection.is_none() && active_ws == "default" {
                if let Some(ref ws) = s.workspace_id {
                    active_ws = ws.clone();
                    active_context.workspace_id = Some(ws.clone());
                }
            }
            if s.worktree_label.is_none() {
                s.worktree_label = Some("default".to_string());
            }
        } else {
            let published_running = active_context
                .terminal_tabs
                .iter()
                .find(|tab| tab.session_id.as_deref() == Some(session_id.as_str()))
                .and_then(|tab| tab.running);
            let running = if published_session_is_registry_live(&state, session_id).await {
                true
            } else {
                published_running.unwrap_or(true)
            };
            sessions.push(RemoteTerminalSession {
                session_id: session_id.clone(),
                title: Some("Terminal".to_string()),
                workspace_id: Some(active_ws.clone()),
                worktree_label: Some("default".to_string()),
                running,
            });
            sessions.sort_by(|left, right| left.session_id.cmp(&right.session_id));
        }
    }

    let daemon_epoch = if let (Some(selection), Some(services)) = (
        active_selection_for_epoch.as_ref(),
        state.machine_services.as_ref(),
    ) {
        match (
            selection.session_id.as_deref(),
            selection.workspace_id.as_deref(),
        ) {
            (Some(session_id), Some(workspace_id))
                if !session_id.starts_with("standby:")
                    && state
                        .daemon_epoch
                        .load(std::sync::atomic::Ordering::Acquire)
                        != 0 =>
            {
                let epoch = crate::scoped_contracts::Epoch(
                    state
                        .daemon_epoch
                        .load(std::sync::atomic::Ordering::Acquire),
                );
                match services
                    .sessions
                    .machine_detail_routed(session_id, epoch)
                    .await
                {
                    Ok(
                        crate::remote::machine_protocol::SessionDetail::Running { session }
                        | crate::remote::machine_protocol::SessionDetail::Exited { session, .. },
                    ) if session.target.session_id == session_id
                        && session.workspace_id == workspace_id
                        && session.target.daemon_epoch == epoch
                        && session
                            .worktree
                            .as_ref()
                            .map(|worktree| worktree.slug.as_str())
                            == selection.worktree_slug.as_deref() =>
                    {
                        Some(epoch)
                    }
                    Ok(_) => None,
                    Err(error) => {
                        tracing::debug!(%error, session_id, "No authoritative epoch for active desktop selection");
                        None
                    }
                }
            }
            _ => None,
        }
    } else {
        None
    };

    let session_attention = std::mem::take(&mut active_context.session_attention);
    Ok(Json(RemoteWorkspaceState {
        projects,
        active_context,
        daemon_epoch,
        active_workspace_id: active_ws,
        worktrees,
        sessions,
        session_attention,
    }))
}
