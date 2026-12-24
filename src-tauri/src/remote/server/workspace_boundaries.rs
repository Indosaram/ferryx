//! Machine API workspace, layout, operation and paste boundaries.

use super::*;

// These adapters own only HTTP extraction. Authorization precedes path/body
// rejection; domain successes and errors pass through unchanged. In particular,
// do not normalize arbitrary responses from legacy routes in middleware.

pub(in crate::remote) async fn project_body(
    request: axum::extract::Request,
    admission: &crate::remote::workspace_api::Admission,
) -> Result<axum::body::Bytes, Refusal> {
    use axum::extract::FromRequest;
    let mut revoked = admission.revoked.clone();
    let deadline = admission
        .deadline
        .min(std::time::Instant::now() + Duration::from_secs(10));
    let extracted = tokio::select! {
        biased;
        _ = revoked.wait_for(|v| *v) => return Err(machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED").into()),
        result = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), axum::body::Bytes::from_request(request, &())) => result.map_err(|_| machine_error(StatusCode::GATEWAY_TIMEOUT, "TIMEOUT"))?,
    };
    extracted.map_err(|error| {
        let too_large = error.status() == StatusCode::PAYLOAD_TOO_LARGE;
        let response = if too_large {
            machine_error(StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE")
        } else {
            machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST")
        };
        response.into()
    })
}

pub(super) async fn worktree_mutation_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    let auth_state = state.clone();
    // Read on this task: the browser session the middleware verified is not visible on the
    // blocking workers below.
    let credential = RequestCredential::of(&headers);
    let auth_credential = credential.clone();
    let permit = crate::remote::workspace_api::AUTH_SLOTS
        .clone()
        .try_acquire_owned()
        .map_err(|_| machine_error(StatusCode::TOO_MANY_REQUESTS, "CAPACITY_EXCEEDED"))?;
    let device = tokio::time::timeout(
        Duration::from_secs(10),
        crate::ipc::run_blocking(move || {
            let _permit = permit;
            Ok(auth_credential
                .and_then(|credential| credential.device(&auth_state.auth_manager))
                .ok_or_else(|| machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED")))
        }),
    )
    .await
    .map_err(|_| machine_error(StatusCode::GATEWAY_TIMEOUT, "TIMEOUT"))?
    .map_err(|_| {
        machine_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
    })??;
    let delete = request.method() == axum::http::Method::DELETE;
    if device.access_scope == DeviceAccessScope::Machine {
        let admission = crate::remote::workspace_api::admit_until(
            state.clone(),
            headers.clone(),
            true,
            &uuid::Uuid::new_v4().to_string(),
            deadline,
        )
        .await?;
        let body = project_body(request, &admission).await?;
        return Ok(crate::remote::workspace_api::ADMISSION
            .scope(
                admission,
                crate::remote::workspace_api::worktrees::mutate_worktree(
                    state, headers, body, delete,
                ),
            )
            .await);
    }
    use axum::extract::FromRequest;
    if state.machine_services.is_some() {
        let body = tokio::time::timeout(
            Duration::from_secs(10),
            axum::body::Bytes::from_request(request, &()),
        )
        .await
        .map_err(|_| machine_error(StatusCode::GATEWAY_TIMEOUT, "TIMEOUT"))?
        .map_err(IntoResponse::into_response)?;
        return Ok(crate::remote::workspace_api::worktrees::legacy(
            state, headers, body, delete, deadline,
        )
        .await);
    }
    let revoked = state
        .auth_manager
        .device_revocation(&device.id)
        .map_err(|_| machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED"))?;
    let cancelled = crate::remote::workspace_api::CancelWork(
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Arc::new(tokio::sync::Notify::new()),
    );
    let budget = crate::worktree::git::GitBudget {
        deadline,
        revoked,
        cancelled: cancelled.0.clone(),
        cancellation: Some(cancelled.1.clone()),
    };
    let body = tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline),
        axum::body::to_bytes(
            request.into_body(),
            crate::remote::machine_protocol::MACHINE_JSON_MAX_BYTES,
        ),
    )
    .await
    .map_err(|_| machine_error(StatusCode::GATEWAY_TIMEOUT, "TIMEOUT"))?
    .map_err(|_| machine_error(StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE"))?;
    let worker = crate::ipc::run_blocking(move || {
        Ok(crate::worktree::git::with_git_budget(
            budget,
            || -> Result<Response, Refusal> {
                let auth_state = state.clone();
                let credential = credential
                    .ok_or_else(|| machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED"))?;
                let response = if delete {
                    let payload = serde_json::from_slice::<RemoteDeleteWorktreeRequest>(&body)
                        .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
                    delete_worktree_blocking(State(state), &credential, Json(payload))
                        .into_response()
                } else {
                    let payload = serde_json::from_slice::<RemoteCreateWorktreeRequest>(&body)
                        .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
                    create_worktree_blocking(State(state), &credential, Json(payload))
                        .into_response()
                };
                credential
                    .device(&auth_state.auth_manager)
                    .ok_or_else(|| machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED"))?;
                Ok(response)
            },
        ))
    });
    tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), worker)
        .await
        .map_err(|_| machine_error(StatusCode::GATEWAY_TIMEOUT, "TIMEOUT"))?
        .map_err(|_| {
            machine_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "MACHINE_SERVICE_UNAVAILABLE",
            )
        })?
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DesktopWorktreeListQuery {
    pub(super) workspace_id: Option<String>,
    #[serde(rename = "workspace_id")]
    pub(super) workspace_id_snake: Option<String>,
}

pub(super) async fn worktree_list_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let Ok(device) = authenticate_bearer_or_cookie(&state, &headers).await else {
        return machine_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED");
    };

    if device.access_scope == DeviceAccessScope::Machine && state.machine_services.is_some() {
        return crate::remote::workspace_api::worktrees::read(
            state,
            headers,
            uri.query().map(str::to_owned),
            false,
        )
        .await;
    }

    let axum::extract::Query(q) =
        match axum::extract::Query::<DesktopWorktreeListQuery>::try_from_uri(&uri) {
            Ok(q) => q,
            Err(_) => return machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"),
        };
    let workspace_id = match q.workspace_id.or(q.workspace_id_snake) {
        Some(id) if !id.trim().is_empty() => id,
        _ => return machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"),
    };

    if let Some(services) = state.machine_services.clone() {
        let ws_query = workspace_id.clone();
        let is_machine_ws = crate::ipc::run_blocking(move || {
            services
                .workspaces
                .catalog()
                .map_err(crate::ipc::IpcError::internal)
                .map(|catalog| catalog.workspaces.contains_key(&ws_query))
        })
        .await;
        match is_machine_ws {
            Ok(true) => {
                return crate::remote::workspace_api::worktrees::read(
                    state,
                    headers,
                    uri.query().map(str::to_owned),
                    false,
                )
                .await;
            }
            Ok(false) => {}
            Err(_) => {
                return machine_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "MACHINE_SERVICE_UNAVAILABLE",
                );
            }
        }
    }

    if let Ok(manager) = state.workspace_registry.manager(&workspace_id) {
        let manager_clone = manager.clone();
        let ws_id = workspace_id.clone();
        let rows_result: Result<Vec<crate::worktree::Worktree>, crate::ipc::IpcError> =
            crate::ipc::run_blocking(move || {
                manager.list_worktrees().map_err(crate::ipc::IpcError::from)
            })
            .await;

        let rows = match rows_result {
            Ok(rows) => rows,
            Err(ipc_err) => {
                let status_code = match ipc_err.code {
                    crate::ipc::IpcErrorCode::WorkspaceNotFound
                    | crate::ipc::IpcErrorCode::WorktreeNotFound => StatusCode::NOT_FOUND,
                    _ => StatusCode::INTERNAL_SERVER_ERROR,
                };
                let mut details = serde_json::Map::new();
                if let Some(serde_json::Value::Object(map)) = ipc_err.details {
                    details = map;
                }
                return machine_error_with_details(
                    status_code,
                    &format!("{:?}", ipc_err.code),
                    &ipc_err.message,
                    details,
                );
            }
        };
        let listed: Vec<crate::remote::machine_protocol::Worktree> = rows
            .into_iter()
            .map(|row| {
                let info = row.orca_info();
                let identity = info
                    .filter(|i| i.ws_id == ws_id && row.path != manager_clone.repo_root())
                    .filter(|i| {
                        manager_clone
                            .worktree_path_for(&i.ws_id, &i.slug)
                            .ok()
                            .as_ref()
                            == Some(&row.path)
                    })
                    .map(|i| crate::remote::machine_protocol::WorktreeIdentity {
                        ws_id: i.ws_id,
                        slug: i.slug,
                    });
                crate::remote::machine_protocol::Worktree {
                    workspace_id: ws_id.clone(),
                    managed: identity.is_some(),
                    root: row.path == manager_clone.repo_root(),
                    identity,
                    path: row.path.to_string_lossy().into_owned(),
                    head: row.head,
                    branch: row.branch,
                    bare: row.bare,
                    detached: row.detached,
                    locked: row.locked,
                    prunable: row.prunable,
                }
            })
            .collect();

        let revision = crate::scoped_contracts::Epoch(state.workspace_registry.revision());
        return (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(crate::remote::machine_protocol::Worktrees {
                revision,
                worktrees: listed,
            }),
        )
            .into_response();
    }

    if crate::ssh::projects::is_remote(&workspace_id) {
        if let Ok(ssh_projects) = crate::remote::ssh::projects(&state).await {
            if let Some(project) = ssh_projects
                .into_iter()
                .find(|p| p.workspace_id == workspace_id)
            {
                let label = crate::remote::ssh::label(&project);
                let worktrees = vec![crate::remote::machine_protocol::Worktree {
                    workspace_id: workspace_id.clone(),
                    managed: false,
                    // An SSH project's checkout lives on another host: no local git write.
                    root: false,
                    identity: None,
                    path: project.repo_root.clone(),
                    head: String::new(),
                    branch: Some(label),
                    bare: false,
                    detached: false,
                    locked: None,
                    prunable: None,
                }];
                let revision = crate::scoped_contracts::Epoch(state.workspace_registry.revision());
                return (
                    StatusCode::OK,
                    [(header::CACHE_CONTROL, "no-store")],
                    Json(crate::remote::machine_protocol::Worktrees {
                        revision,
                        worktrees,
                    }),
                )
                    .into_response();
            }
        }
    }

    machine_error(StatusCode::NOT_FOUND, "PROJECT_NOT_FOUND")
}

pub(super) async fn worktree_status_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    crate::remote::workspace_api::worktrees::read(
        state,
        headers,
        uri.query().map(str::to_owned),
        true,
    )
    .await
}

pub(super) async fn register_project_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    let admission = crate::remote::workspace_api::admit(
        state.clone(),
        headers.clone(),
        true,
        &uuid::Uuid::new_v4().to_string(),
    )
    .await?;
    #[cfg(test)]
    if let Some(probe) = state
        .machine_services
        .as_ref()
        .expect("admitted")
        .workspaces
        .transaction_probe
        .read()
        .clone()
    {
        probe("bodyEntry");
    }
    let body = project_body(request, &admission).await?;
    Ok(crate::remote::workspace_api::ADMISSION
        .scope(
            admission,
            crate::remote::workspace_api::register(State(state), headers, body),
        )
        .await)
}

pub(super) async fn unregister_project_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    path: Result<AxumPath<String>, axum::extract::rejection::PathRejection>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    let admission = crate::remote::workspace_api::admit(
        state.clone(),
        headers.clone(),
        true,
        &uuid::Uuid::new_v4().to_string(),
    )
    .await?;
    let path = path.map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    let body = project_body(request, &admission).await?;
    Ok(crate::remote::workspace_api::ADMISSION
        .scope(
            admission,
            crate::remote::workspace_api::unregister(State(state), path, headers, body),
        )
        .await)
}

/// Authenticates without an admission slot: the layout GET long-polls for 25 s and the layout
/// PUT only touches an in-memory map, so neither may hold a project read/mutation permit.
pub(super) async fn layout_device(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<DeviceInfo, Refusal> {
    let device = authenticate_machine_request_async(state, headers)
        .await
        .map_err(|response| Refusal::from(*response))?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err(machine_error(StatusCode::FORBIDDEN, "MACHINE_ACCESS_REQUIRED").into());
    }
    if state.machine_services.is_none() {
        return Err(machine_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
        .into());
    }
    Ok(device)
}

pub(super) async fn layout_get_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    query: Result<Query<crate::remote::workspace_api::layout::LayoutQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    layout_device(&state, &headers).await?;
    let query = query.map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    Ok(crate::remote::workspace_api::layout::get(State(state), query, headers).await)
}

pub(super) async fn layout_put_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    layout_device(&state, &headers).await?;
    let body = axum::body::to_bytes(
        request.into_body(),
        crate::remote::machine_protocol::MACHINE_JSON_MAX_BYTES,
    )
    .await
    .map_err(|_| machine_error(StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE"))?;
    Ok(crate::remote::workspace_api::layout::put(State(state), headers, body).await)
}

pub(super) async fn operation_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    path: Result<AxumPath<String>, axum::extract::rejection::PathRejection>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    let id = path
        .as_ref()
        .ok()
        .map(|p| p.0.clone())
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let admission =
        crate::remote::workspace_api::admit(state.clone(), headers.clone(), false, &id).await?;
    let path = path.map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    Ok(crate::remote::workspace_api::ADMISSION
        .scope(
            admission,
            crate::remote::workspace_api::operation(State(state), path, headers),
        )
        .await)
}

pub(super) async fn paste_upload_boundary(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    let admission = crate::remote::workspace_api::admit(
        state.clone(),
        headers.clone(),
        true,
        &uuid::Uuid::new_v4().to_string(),
    )
    .await?;
    let body = project_body(request, &admission).await?;
    let req: crate::remote::machine_protocol::PasteUploadChunkRequest =
        crate::remote::machine_protocol::decode_json(
            &body,
            crate::remote::machine_protocol::MACHINE_JSON_MAX_BYTES,
        )
        .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;

    use base64::Engine;
    let chunk_bytes = base64::engine::general_purpose::STANDARD
        .decode(&req.data)
        .map_err(|_| machine_error(StatusCode::BAD_REQUEST, "INVALID_BASE64"))?;

    let saved = match (req.offset, req.total_bytes) {
        (Some(offset), Some(total_bytes)) => {
            let upload_id = req.upload_id.clone();
            let file_name = req.file_name.clone();
            crate::ipc::run_blocking(move || {
                crate::clipboard_image::save_paste_chunk_v2(
                    &upload_id,
                    &file_name,
                    req.chunk_index,
                    req.total_chunks,
                    offset,
                    total_bytes,
                    &chunk_bytes,
                )
            })
            .await
            .map_err(|e| machine_error(StatusCode::INTERNAL_SERVER_ERROR, &e.message))?
        }
        (None, None) => {
            let upload_id = req.upload_id.clone();
            let file_name = req.file_name.clone();
            crate::ipc::run_blocking(move || {
                crate::clipboard_image::save_paste_chunk(
                    &upload_id,
                    &file_name,
                    req.chunk_index,
                    req.total_chunks,
                    &chunk_bytes,
                )
            })
            .await
            .map_err(|e| machine_error(StatusCode::INTERNAL_SERVER_ERROR, &e.message))?
        }
        _ => {
            return Err(machine_error(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST: offset and totalBytes must both be present or both absent",
            )
            .into());
        }
    };

    let res = crate::remote::machine_protocol::PasteUploadChunkResult {
        remote_path: saved.map(|p| p.to_string_lossy().into_owned()),
        chunk_index: req.chunk_index,
    };
    Ok(Json(res).into_response())
}
