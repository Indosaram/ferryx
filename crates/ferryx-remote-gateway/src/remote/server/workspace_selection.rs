//! Workspace selection and blocking worktree create/delete.

use super::*;

pub const REMOTE_SELECTION_REQUEST_EVENT: &str = "remote_selection_requested";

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
        let selection = state.active_selection();
        let tab_is_available = selection.as_ref().is_some_and(|selection| {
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

    let event_payload = RemoteSelectionRequestPayload {
        workspace_id: payload.workspace_id,
        create_terminal: payload.create_terminal,
        worktree: worktree_identity,
        worktree_slug,
        worktree_label,
        worktree_path,
        session_id: payload.session_id,
        tab_id: payload.tab_id,
    };

    // Per-device selection (todo 11): record the selection as the requesting device's
    // own focus. The desktop event is informational only: the desktop focus is invariant
    // under remote selection, so only this device's own selection changes, and a socket
    // bound to this device follows it while the desktop and every other device keep theirs.
    let device_selection = RemoteActiveDesktopSelection {
        workspace_id: Some(event_payload.workspace_id.clone()),
        worktree_slug: event_payload.worktree_slug.clone(),
        worktree_label: event_payload.worktree_label.clone(),
        session_id: event_payload.session_id.clone(),
        tab_id: event_payload.tab_id.clone(),
        ..RemoteActiveDesktopSelection::default()
    };
    state.set_device_selection(&device.id, &device_selection);
    state.emit_desktop_event(
        REMOTE_SELECTION_REQUEST_EVENT,
        serde_json::to_value(&event_payload).unwrap_or(serde_json::Value::Null),
    );

    Ok(Json(event_payload))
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
