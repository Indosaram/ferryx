//! Workspace selection and blocking worktree create/delete.

use super::*;

use crate::remote::agent_control_service::AGENT_SPAWNED_EVENT;

pub async fn select_workspace(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(payload): Json<RemoteSelectWorkspaceRequest>,
) -> Result<Json<RemoteSelectionRequestPayload>, (StatusCode, String)> {
    let device = authenticate_bearer(&state, &headers).await?;

    if device.permission != DevicePermission::Control {
        return Err((
            StatusCode::FORBIDDEN,
            "View-only device cannot request workspace selection".into(),
        ));
    }

    if payload.create_terminal && (payload.tab_id.is_some() || payload.session_id.is_some()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "Terminal creation cannot select an existing terminal".into(),
        ));
    }

    let is_ssh = crate::ssh::projects::is_remote(&payload.workspace_id);
    if is_ssh {
        let projects = crate::remote::ssh::projects(&state).await.map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "SSH inventory unavailable".into(),
            )
        })?;
        if !projects
            .iter()
            .any(|project| project.workspace_id == payload.workspace_id)
            || payload.worktree.is_some()
            || payload.worktree_slug.is_some()
            || payload.worktree_path.is_some()
        {
            return Err((StatusCode::BAD_REQUEST, "SSH project is unavailable".into()));
        }
    } else {
        state
            .workspace_registry
            .manager(&payload.workspace_id)
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    }

    if let Some(session_id) = payload.session_id.as_deref() {
        let details = state.session_backend.describe_session(session_id).await;
        // A pane with no process can still be opened while this host holds it for restore. Its
        // own records say so, never the request.
        let workspace = match &details {
            Ok(details) if details.running => details.workspace_id.clone(),
            _ => state
                .machine_services
                .as_ref()
                .and_then(|services| services.sessions.held_pane_workspace(session_id)),
        };
        if workspace.is_none() && details.is_err() {
            return Err((StatusCode::BAD_REQUEST, "Session unavailable".into()));
        }
        if workspace.as_deref() != Some(&payload.workspace_id) {
            return Err((
                StatusCode::BAD_REQUEST,
                "Session does not belong to project".into(),
            ));
        }
    }

    let mut managed_worktree_path = None;
    let (worktree_identity, worktree_slug, worktree_label, worktree_path) =
        if let Some(ref wt) = payload.worktree {
            if payload.worktree_path.is_some() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "worktreePath cannot be combined with a managed worktree identity".into(),
                ));
            }
            let (_, resolved_wt) = state
                .workspace_registry
                .resolve_worktree(&payload.workspace_id, wt)
                .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
            let label = resolved_wt
                .branch_short_name()
                .map(str::to_string)
                .or_else(|| payload.worktree_label.clone());
            managed_worktree_path = Some(resolved_wt.path.to_string_lossy().into_owned());
            (Some(wt.clone()), Some(wt.slug.clone()), label, None)
        } else if let Some(ref slug) = payload.worktree_slug {
            if payload.worktree_path.is_some() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "worktreePath cannot be combined with worktreeSlug".into(),
                ));
            }
            let ident = WorktreeIdentity {
                ws_id: payload.workspace_id.clone(),
                slug: slug.clone(),
            };
            let (_, resolved_wt) = state
                .workspace_registry
                .resolve_worktree(&payload.workspace_id, &ident)
                .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
            let label = resolved_wt
                .branch_short_name()
                .map(str::to_string)
                .or_else(|| payload.worktree_label.clone());
            managed_worktree_path = Some(resolved_wt.path.to_string_lossy().into_owned());
            (Some(ident), Some(slug.clone()), label, None)
        } else if let Some(ref raw_wt_path) = payload.worktree_path {
            if raw_wt_path.len() > 4096
                || raw_wt_path.chars().any(char::is_control)
                || !std::path::Path::new(raw_wt_path).is_absolute()
            {
                return Err((StatusCode::BAD_REQUEST, "Invalid worktreePath".into()));
            }
            let mgr = state
                .workspace_registry
                .manager(&payload.workspace_id)
                .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
            let candidate = std::path::PathBuf::from(raw_wt_path);
            let verified = ferryx_foundation::blocking::run_blocking(move || {
                Ok(mgr.resolve_registered_worktree_path(&candidate))
            })
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
            let normalized = crate::daemon::session_service::normalize_process_cwd(&verified);
            (
                None,
                None,
                payload.worktree_label.clone(),
                Some(normalized.to_string_lossy().into_owned()),
            )
        } else {
            (None, None, payload.worktree_label.clone(), None)
        };

    if let Some(tab_id) = payload.tab_id.as_deref() {
        // The desktop's inventory, plus the device's view of it, which also carries a pane
        // the device opened that has no desktop tab yet.
        let views = [
            state.active_selection(),
            state.selection_for_device(&device.id),
        ];
        let tab_is_available = views.iter().flatten().any(|selection| {
            selection.workspace_id.as_deref() == Some(payload.workspace_id.as_str())
                && selection.terminal_tabs.iter().any(|tab| {
                    tab.id == tab_id
                        && tab
                            .worktree_slug
                            .as_deref()
                            .or(selection.worktree_slug.as_deref())
                            == worktree_slug.as_deref()
                        && payload
                            .session_id
                            .as_deref()
                            .is_none_or(|id| tab.session_id.as_deref() == Some(id))
                })
        });
        if !tab_is_available {
            return Err((
                StatusCode::BAD_REQUEST,
                "Requested terminal tab is not available in the active desktop context".into(),
            ));
        }
    }

    let mut selected = RemoteSelectionRequestPayload {
        workspace_id: payload.workspace_id,
        create_terminal: payload.create_terminal,
        worktree: worktree_identity,
        worktree_slug,
        worktree_label,
        worktree_path,
        session_id: payload.session_id,
        tab_id: payload.tab_id,
    };

    // A selection is the requesting device's own focus (todo 11): the desktop is neither
    // told nor moved. A new terminal is opened by this host itself, and the desktop only
    // learns that a pane exists so it can add a background tab for it.
    if selected.create_terminal {
        let cwd = if is_ssh {
            None
        } else {
            match managed_worktree_path.or_else(|| selected.worktree_path.clone()) {
                Some(path) => Some(path),
                None => Some(
                    state
                        .workspace_registry
                        .manager(&selected.workspace_id)
                        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
                        .repo_root()
                        .to_string_lossy()
                        .into_owned(),
                ),
            }
        };
        selected.session_id = Some(open_terminal(&state, &device.id, &selected, cwd).await?);
    }

    state.set_device_selection(
        &device.id,
        &RemoteActiveDesktopSelection {
            workspace_id: Some(selected.workspace_id.clone()),
            worktree_slug: selected.worktree_slug.clone(),
            worktree_label: selected.worktree_label.clone(),
            session_id: selected.session_id.clone(),
            tab_id: selected.tab_id.clone(),
            ..RemoteActiveDesktopSelection::default()
        },
    );

    Ok(Json(selected))
}

async fn open_terminal(
    state: &Arc<RemoteGatewayState>,
    device_id: &str,
    selected: &RemoteSelectionRequestPayload,
    cwd: Option<String>,
) -> Result<String, (StatusCode, String)> {
    let services = state.machine_services.as_ref().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "MACHINE_SERVICE_UNAVAILABLE".into(),
    ))?;
    let session_id = services
        .sessions
        .spawn_shell_pane(
            &uuid::Uuid::new_v4().to_string(),
            &selected.workspace_id,
            selected.worktree.clone(),
            cwd.clone(),
        )
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error))?;
    // A device may attach what it created without a separate approval.
    let grants = state.device_grants.clone();
    let (owner, workspace, created) = (
        device_id.to_string(),
        selected.workspace_id.clone(),
        session_id.clone(),
    );
    ferryx_foundation::blocking::run_blocking(move || {
        grants
            .grant_created_session(&owner, &workspace, &created)
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await
    .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    state.emit_to_desktop(
        AGENT_SPAWNED_EVENT,
        serde_json::json!({
            "sessionId": session_id,
            "parentSessionId": null,
            "depth": 0,
            "workspaceId": selected.workspace_id,
            "cwd": cwd,
            "agent": null,
            "name": null,
            "remoteTerminal": true,
            "daemonEpoch": state.daemon_epoch.load(std::sync::atomic::Ordering::Acquire).to_string(),
        }),
    );
    Ok(session_id)
}

pub fn create_worktree_blocking(
    State(state): State<Arc<RemoteGatewayState>>,
    token: &str,
    Json(payload): Json<RemoteCreateWorktreeRequest>,
) -> Result<Json<RemoteWorktreeInfo>, (StatusCode, String)> {
    let device = state
        .auth_manager
        .validate_token(token)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    if device.permission != DevicePermission::Control {
        return Err((
            StatusCode::FORBIDDEN,
            "View-only device cannot create worktrees".into(),
        ));
    }

    let mgr = state
        .workspace_registry
        .manager(&payload.workspace_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    let path = mgr
        .worktree_path_for(&payload.worktree.ws_id, &payload.worktree.slug)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    let options = CreateWorktreeOptions {
        ws_id: payload.worktree.ws_id,
        slug: payload.worktree.slug,
        path,
        base_ref: payload.base_ref,
    };

    let created = mgr
        .create_worktree(options)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(RemoteWorktreeInfo {
        worktree_slug: created.orca_info().map(|info| info.slug),
        worktree_label: created.branch_short_name().map(str::to_string),
        attention: None,
    }))
}

pub fn delete_worktree_blocking(
    State(state): State<Arc<RemoteGatewayState>>,
    token: &str,
    Json(payload): Json<RemoteDeleteWorktreeRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = state
        .auth_manager
        .validate_token(token)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    if device.permission != DevicePermission::Control {
        return Err((
            StatusCode::FORBIDDEN,
            "View-only device cannot delete worktrees".into(),
        ));
    }

    let (mgr, worktree) = state
        .workspace_registry
        .resolve_worktree(&payload.workspace_id, &payload.worktree)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    mgr.delete_worktree_and_branch(&worktree.path, payload.delete_branch.unwrap_or(false))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(StatusCode::NO_CONTENT)
}
