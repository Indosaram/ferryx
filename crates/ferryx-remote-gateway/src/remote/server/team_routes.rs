//! Team, inbox, triage, device log and history search routes.

use super::*;

/// Refuses an end-to-end route with `error`'s code and message on the machine error envelope.
pub fn ipc_refusal(error: ferryx_foundation::ipc_error::IpcError) -> Response {
    use ferryx_foundation::ipc_error::IpcErrorCode as Code;
    let status = match &error.code {
        Code::InvalidArgument | Code::InvalidRequest | Code::InvalidPath => StatusCode::BAD_REQUEST,
        Code::PermissionDenied => StatusCode::FORBIDDEN,
        Code::NotFound
        | Code::WorkspaceNotFound
        | Code::WorktreeNotFound
        | Code::SessionNotFound => StatusCode::NOT_FOUND,
        Code::RequestConflict | Code::DirtyWorktree => StatusCode::CONFLICT,
        Code::Timeout | Code::OperationOutcomeUnknown => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let details = match error.details {
        Some(serde_json::Value::Object(details)) => details,
        _ => serde_json::Map::new(),
    };
    machine_error_with_details(status, &error.code.to_string(), &error.message, details)
}

/// A machine-scoped caller that may control this host: every end-to-end write requires one.
pub fn machine_control_device(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<DeviceInfo, Box<Response>> {
    let device = authenticate_machine_request(state, headers)?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err(Box::new(machine_error(
            StatusCode::FORBIDDEN,
            "MACHINE_ACCESS_REQUIRED",
        )));
    }
    Ok(device)
}

pub fn ferryx_data_dir() -> Result<PathBuf, Response> {
    crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key)).ok_or_else(|| {
        machine_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "MACHINE_SERVICE_UNAVAILABLE",
        )
    })
}

/// Runs one team-machine operation named by an end-to-end REST route: the route's path id is
/// written into the body under `id_field` and the operation goes through the same handler as
/// `/api/v1/agent-control/team/{opName}`.
pub async fn team_route(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    op_name: &str,
    path_id: Option<(&str, String)>,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let body = body.map(|Json(mut value)| {
        if let (Some(fields), Some((field, id))) = (value.as_object_mut(), path_id) {
            fields.insert(field.into(), serde_json::Value::String(id));
        }
        Json(value)
    });
    agent_control_service::http_team(State(state), headers, AxumPath(op_name.to_string()), body)
        .await
}

pub type TeamBody = Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>;

/// `POST /api/v1/agent-control/inbox`: one inbox ask.
pub async fn inbox_ask_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    team_route(state, headers, "ask", None, body).await
}

/// `POST /api/v1/agent-control/inbox/secret`: an ask whose answer is sealed to the asker.
pub async fn inbox_secret_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    team_route(state, headers, "ask", None, body).await
}

/// `POST /api/v1/agent-control/inbox/{askId}/answer`.
pub async fn inbox_answer_route(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(ask_id): AxumPath<String>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    team_route(state, headers, "inboxAnswer", Some(("askId", ask_id)), body).await
}

/// `POST /api/v1/agent-control/inbox/{askId}/cancel`.
pub async fn inbox_cancel_route(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(ask_id): AxumPath<String>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    team_route(state, headers, "inboxCancel", Some(("askId", ask_id)), body).await
}

/// `POST /api/v1/agent-control/sessions/{sessionId}/triage`.
pub async fn session_triage_route(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    team_route(
        state,
        headers,
        "triage",
        Some(("sessionId", session_id)),
        body,
    )
    .await
}

/// `POST /api/v1/agent-control/sessions/{sessionId}/scheduled-send`.
pub async fn session_scheduled_send_route(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    body: TeamBody,
) -> Response {
    team_route(
        state,
        headers,
        "scheduledSend",
        Some(("sessionId", session_id)),
        body,
    )
    .await
}

/// `POST /api/v1/device-logs`: the caller's own diagnostic events, stored under its device id.
pub async fn device_logs_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let device = match authenticate_machine_request(&state, &headers) {
        Ok(device) => device,
        Err(response) => return *response,
    };
    let data_dir = match ferryx_data_dir() {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    match crate::remote::device_logs::ingest_device_logs(data_dir, &device.id, body).await {
        Ok(receipt) => ([(header::CACHE_CONTROL, "no-store")], Json(receipt)).into_response(),
        Err(error) => {
            let code = match error {
                crate::remote::device_logs::DeviceLogsError::InvalidDeviceId
                | crate::remote::device_logs::DeviceLogsError::MalformedPayload => {
                    "INVALID_REQUEST"
                }
                crate::remote::device_logs::DeviceLogsError::PayloadTooLarge => "PAYLOAD_TOO_LARGE",
                crate::remote::device_logs::DeviceLogsError::Storage(_) => "INTERNAL_ERROR",
            };
            machine_error_with_details(
                error.status(),
                code,
                &error.to_string(),
                serde_json::Map::new(),
            )
        }
    }
}

/// The largest history page one end-to-end search answers.
pub const HISTORY_SEARCH_PAGE_MAX: usize = 100;

/// `GET /api/v1/agent-history/search`: one sanitized page of this host's indexed history. Tags
/// repeat (`tags=a&tags=b`), so the query string is parsed here rather than by `Query`.
pub async fn agent_history_search_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Response {
    let device = match authenticate_machine_request(&state, &headers) {
        Ok(device) => device,
        Err(response) => return *response,
    };
    if device.access_scope != DeviceAccessScope::Machine {
        return machine_error(StatusCode::FORBIDDEN, "MACHINE_ACCESS_REQUIRED");
    }
    let (mut query, mut provider, mut cursor, mut tags) = (String::new(), None, None, Vec::new());
    let (mut limit, mut human_only) = (30usize, false);
    for (key, value) in url::form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "query" => query = value.into_owned(),
            "provider" => provider = Some(value.into_owned()),
            "cursor" => cursor = Some(value.into_owned()),
            "tags" => tags.push(value.into_owned()),
            "humanOnly" => human_only = value == "true",
            "limit" => match value.parse::<usize>() {
                Ok(parsed) => limit = parsed.min(HISTORY_SEARCH_PAGE_MAX),
                Err(_) => return machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"),
            },
            _ => {}
        }
    }
    let page = ferryx_foundation::blocking::run_blocking(move || {
        crate::remote_ipc::agent_history::search_for_remote(
            crate::agent_history::history::index::IndexedSearchQuery {
                provider: provider.as_deref(),
                account_id: None,
                cwd: None,
                tags: &tags,
                human_only,
                query: &query,
                cursor: cursor.as_deref(),
                limit,
            },
        )
    })
    .await;
    match page {
        Ok(page) => ([(header::CACHE_CONTROL, "no-store")], Json(page)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}

/// `GET /api/v1/agent-history/read`: one paginated page of a past conversation by `entryKey`.
pub async fn agent_history_read_route(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Response {
    let device = match authenticate_machine_request(&state, &headers) {
        Ok(device) => device,
        Err(response) => return *response,
    };
    if device.access_scope != DeviceAccessScope::Machine {
        return machine_error(StatusCode::FORBIDDEN, "MACHINE_ACCESS_REQUIRED");
    }
    let (mut entry_key, mut cursor, mut limit) = (None::<String>, None::<String>, 20usize);
    for (key, value) in url::form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "entryKey" => entry_key = Some(value.into_owned()),
            "cursor" => cursor = Some(value.into_owned()),
            "limit" => match value.parse::<usize>() {
                Ok(parsed) => limit = parsed.clamp(1, HISTORY_SEARCH_PAGE_MAX),
                Err(_) => return machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST"),
            },
            _ => {}
        }
    }
    let Some(entry_key) = entry_key.filter(|k| !k.trim().is_empty()) else {
        return machine_error(StatusCode::BAD_REQUEST, "INVALID_REQUEST");
    };
    let page = ferryx_foundation::blocking::run_blocking(move || {
        crate::remote_ipc::agent_history::read_for_remote(&entry_key, cursor.as_deref(), limit)
    })
    .await;
    match page {
        Ok(page) => ([(header::CACHE_CONTROL, "no-store")], Json(page)).into_response(),
        Err(error) => ipc_refusal(error),
    }
}
