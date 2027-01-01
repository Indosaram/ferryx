//! Machine HTTP adapters. PTYs are created only by DaemonSessionService.
use super::{machine_protocol::*, server::Refusal, state::RemoteGatewayState, workspace_api};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use sha2::{Digest, Sha256};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Instant,
};

pub fn failure(code: &str, request: &str) -> Response {
    failure_with(code, request, Default::default())
}

/// The not-found answer for a session id that `replacement` took over.
pub(crate) fn replaced_failure(replacement: String, request: &str) -> Response {
    let mut details = serde_json::Map::new();
    details.insert("replacementSessionId".into(), replacement.into());
    failure_with("SESSION_NOT_FOUND", request, details)
}

/// The not-found answer for a pane whose end is on record. Readers without `paneEnded` see the
/// plain refusal.
fn ended_failure(end: crate::machine_backend::EndedPane, request: &str) -> Response {
    let mut details = serde_json::Map::new();
    end.describe(&mut details);
    failure_with("SESSION_NOT_FOUND", request, details)
}

fn failure_with(
    code: &str,
    request: &str,
    details: serde_json::Map<String, serde_json::Value>,
) -> Response {
    let status = match code {
        "UNAUTHORIZED" => 401,
        "MACHINE_ACCESS_REQUIRED" | "PROCESS_PROTECTED" | "PERMISSION_DENIED" => 403,
        "SESSION_NOT_FOUND" | "PROJECT_NOT_FOUND" | "WORKTREE_NOT_FOUND" | "PROCESS_NOT_FOUND" => {
            404
        }
        "REQUEST_CONFLICT"
        | "OPERATION_OUTCOME_UNKNOWN"
        | "OPERATION_RESULT_EXPIRED"
        | "STALE_EPOCH"
        | "SESSION_EXPIRED"
        | "SESSION_OWNERSHIP_CHANGED"
        | "CONTROL_CONFLICT"
        | "PARENT_SESSION_MISMATCH"
        | "AGENT_SESSION_CONFLICT"
        | "AGENT_CONTINUE_CONFLICT"
        | "PROCESS_IDENTITY_MISMATCH"
        | crate::daemon::protocol::PANE_NOT_RESTORABLE => 409,
        "AGENT_RESUME_UNSUPPORTED"
        | "AGENT_CONTINUE_UNSUPPORTED"
        | "AGENT_LAUNCH_UNSUPPORTED"
        | "AGENT_NOT_INSTALLED"
        | "MACHINE_OWNER_UNSUPPORTED" => 422,
        "CAPACITY_EXCEEDED" => 429,
        "MACHINE_SERVICE_UNAVAILABLE" | "HOST_UNAVAILABLE" | "HANDOVER_BUSY" => 503,
        "TIMEOUT" => 504,
        "PAYLOAD_TOO_LARGE" => 413,
        _ => 400,
    };
    json(
        status,
        ErrorEnvelope {
            error: MachineError {
                code: code.into(),
                message: code.into(),
                retryable: matches!(status, 429 | 503 | 504),
                request_id: request.into(),
                details: details.into_iter().collect(),
            },
        },
    )
}
fn json(status: u16, value: impl serde::Serialize) -> Response {
    (
        StatusCode::from_u16(status).expect("status"),
        [("cache-control", "no-store")],
        Json(value),
    )
        .into_response()
}
fn replay(record: super::machine_operation_journal::Record) -> Response {
    match record.operation {
        Operation::Completed {
            request_id,
            outcome,
        } => match *outcome {
            OperationOutcome::Session { session } => json(record.status, session),
            OperationOutcome::NoContent => {
                (StatusCode::NO_CONTENT, [("cache-control", "no-store")]).into_response()
            }
            OperationOutcome::Error { error } => json(record.status, ErrorEnvelope { error }),
            outcome => json(
                record.status,
                Operation::Completed {
                    request_id,
                    outcome: Box::new(outcome),
                },
            ),
        },
        Operation::OutcomeUnknown { request_id } => {
            failure("OPERATION_OUTCOME_UNKNOWN", &request_id)
        }
        Operation::ResultExpired { request_id } => failure("OPERATION_RESULT_EXPIRED", &request_id),
        operation => json(record.status, operation),
    }
}
async fn reconcile(
    workspaces: Arc<crate::daemon::workspace_service::DaemonWorkspaceService>,
    device: String,
    request: String,
) -> Result<Option<super::machine_operation_journal::Record>, String> {
    ferryx_foundation::blocking::run_blocking(move || {
        Ok(workspaces.journal.reconcile(&device, &request))
    })
    .await
    .map_err(|_| "MACHINE_SERVICE_UNAVAILABLE".to_string())?
}
fn keys(value: &serde_json::Value, allowed: &[&str]) -> Result<(), String> {
    if value
        .as_object()
        .is_none_or(|map| map.keys().any(|key| !allowed.contains(&key.as_str())))
    {
        return Err("INVALID_REQUEST".into());
    }
    Ok(())
}
fn decode_create(body: &[u8]) -> Result<CreateSessionRequest, String> {
    let value: serde_json::Value =
        decode_json(body, MACHINE_JSON_MAX_BYTES).map_err(|_| "INVALID_REQUEST")?;
    keys(
        &value,
        &[
            "requestId",
            "workspaceId",
            "worktree",
            "worktreePath",
            "cols",
            "rows",
            "inheritFromSessionId",
            "cwdRelative",
            "startup",
            "shell",
            "opener",
        ],
    )?;
    if !value["worktree"].is_null() {
        keys(&value["worktree"], &["wsId", "slug"])?;
    }
    super::machine_protocol::validate_create_startup(&value["startup"])?;
    if value["startup"]["kind"] == "agentContinue" {
        let mode = match value["startup"]["mode"].as_str() {
            Some("fork") => crate::daemon::protocol::ContinueMode::Fork,
            _ => crate::daemon::protocol::ContinueMode::Resume,
        };
        crate::terminal::continue_startup::continue_supported(
            &[crate::daemon::protocol::TERMINAL_CONTINUE_CAPABILITY],
            value["startup"]["agentType"].as_str().unwrap_or(""),
            mode,
            crate::terminal::continue_startup::ContinueSurface::Machine,
        )
        .map_err(str::to_string)?;
    }
    let request: CreateSessionRequest =
        serde_json::from_value(value).map_err(|_| "INVALID_REQUEST")?;
    if let Startup::AgentLaunch {
        agent_type,
        model,
        effort,
        permission_mode,
    } = &request.startup
    {
        crate::terminal::launch_startup::resolve_agent_launch_plan(
            agent_type,
            model.as_deref(),
            effort.as_deref(),
            permission_mode.as_deref(),
        )
        .map_err(str::to_string)?;
    }
    if request.cols == 0
        || request.rows == 0
        || request.cols > 1000
        || request.rows > 1000
        || (request.cwd_relative.is_some() && request.inherit_from_session_id.is_some())
        || (request.worktree_path.is_some()
            && (request.worktree.is_some() || request.inherit_from_session_id.is_some()))
        || request
            .worktree
            .as_ref()
            .is_some_and(|w| w.ws_id != request.workspace_id)
    {
        return Err("INVALID_REQUEST".into());
    }
    if let Some(worktree_path) = &request.worktree_path {
        if worktree_path.len() > 4096
            || worktree_path.chars().any(char::is_control)
            || !std::path::Path::new(worktree_path).is_absolute()
        {
            return Err("INVALID_PATH".into());
        }
    }
    if let Some(shell) = &request.shell {
        // Only a plain shell pane has a program to replace; an agent startup names its own.
        if !matches!(request.startup, Startup::Shell)
            || shell.len() > 4096
            || shell.chars().any(char::is_control)
        {
            return Err("INVALID_REQUEST".into());
        }
    }
    if let Some(relative) = &request.cwd_relative {
        if relative.len() > 4096
            || relative.chars().any(char::is_control)
            || std::path::Path::new(relative).components().any(|c| {
                !matches!(
                    c,
                    std::path::Component::Normal(_) | std::path::Component::CurDir
                )
            })
        {
            return Err("INVALID_PATH".into());
        }
    }
    Ok(request)
}

pub async fn create(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    mutation(state, headers, request, None).await
}
pub async fn close(
    State(state): State<Arc<RemoteGatewayState>>,
    path: Result<Path<String>, axum::extract::rejection::PathRejection>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Result<Response, Refusal> {
    // Keep malformed path rejection behind authenticated admission too.
    mutation(state, headers, request, Some(path.map(|p| p.0))).await
}
/// `RetryPaneRestore`, admitted exactly as session create is.
pub async fn restore(
    State(state): State<Arc<RemoteGatewayState>>,
    path: Result<Path<String>, axum::extract::rejection::PathRejection>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    let id = uuid::Uuid::new_v4().to_string();
    let admission = workspace_api::admit(state.clone(), headers, true, &id).await?;
    let Path(session_id) = path.map_err(|_| failure("INVALID_REQUEST", &id))?;
    let sessions = state
        .machine_services
        .as_ref()
        .expect("admitted")
        .sessions
        .clone();
    let mut revoked = admission.revoked.clone();
    let deadline = tokio::time::Instant::from_std(admission.deadline);
    // A restore that has started is not cancelled with its request.
    let task =
        ferryx_foundation::task::spawn(
            async move { sessions.retry_pane_restore(&session_id).await },
        );
    tokio::select! {
        biased;
        _ = revoked.wait_for(|v| *v) => Err(failure("UNAUTHORIZED", &id).into()),
        result = tokio::time::timeout_at(deadline, task) => match result {
            Ok(Ok(Ok(()))) => Ok(
                (StatusCode::NO_CONTENT, [("cache-control", "no-store")]).into_response()
            ),
            Ok(Ok(Err(refused))) => Err(match refused.survivor {
                Some((pid, command)) => {
                    let mut details = serde_json::Map::new();
                    details.insert("survivorPid".into(), pid.into());
                    details.insert("survivorCommand".into(), command.into());
                    failure_with(&refused.code, &id, details)
                }
                None => failure(&refused.code, &id),
            }
            .into()),
            Ok(Err(_)) => Err(failure("OPERATION_OUTCOME_UNKNOWN", &id).into()),
            Err(_) => Err(failure("TIMEOUT", &id).into()),
        }
    }
}
async fn mutation(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    request: axum::extract::Request,
    path: Option<Result<String, axum::extract::rejection::PathRejection>>,
) -> Result<Response, Refusal> {
    let fallback = uuid::Uuid::new_v4().to_string();
    let admission = workspace_api::admit(state.clone(), headers.clone(), true, &fallback).await?;
    let body = super::server::project_body(request, &admission).await?;
    let close_id = path
        .transpose()
        .map_err(|_| failure("INVALID_REQUEST", &fallback))?;
    let value: serde_json::Value =
        serde_json::from_slice(&body).map_err(|_| failure("INVALID_REQUEST", &fallback))?;
    let operation_id = value["requestId"]
        .as_str()
        .filter(|s| uuid::Uuid::parse_str(s).is_ok())
        .unwrap_or(&fallback)
        .to_string();
    let deadline = admission.deadline;
    let mut revoked = admission.revoked.clone();
    let cancel = workspace_api::CancelWork(
        Arc::new(AtomicBool::new(false)),
        Arc::new(tokio::sync::Notify::new()),
    );
    let cancelled = cancel.0.clone();
    let device = admission.device.clone();
    let check: Arc<dyn Fn() -> Result<(), String> + Send + Sync> = Arc::new(move || {
        if *admission.revoked.borrow() {
            return Err("UNAUTHORIZED".into());
        }
        if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err("TIMEOUT".into());
        }
        Ok(())
    });
    let id = operation_id.clone();
    let task = ferryx_foundation::task::spawn(async move {
        check().map_err(|e| failure(&e, &id))?;
        let services = state.machine_services.as_ref().expect("admitted");
        let kind = if close_id.is_some() {
            "closeSession"
        } else {
            "createSession"
        };
        let create = if close_id.is_none() {
            let decoded = decode_create(&body).map_err(|e| failure(&e, &id))?;
            if matches!(decoded.startup, Startup::AgentContinue { .. })
                && !super::server::machine_terminal_ready(&state)
            {
                return Err(failure("AGENT_CONTINUE_UNSUPPORTED", &id));
            }
            if matches!(decoded.startup, Startup::AgentLaunch { .. })
                && !super::server::machine_terminal_ready(&state)
            {
                return Err(failure(
                    crate::terminal::launch_startup::AGENT_LAUNCH_UNSUPPORTED,
                    &id,
                ));
            }
            Some(decoded)
        } else {
            None
        };
        let close = if close_id.is_some() {
            keys(&value, &["requestId", "daemonEpoch", "removePanes"])
                .map_err(|e| failure(&e, &id))?;
            Some(
                serde_json::from_value::<CloseSessionRequest>(value)
                    .map_err(|_| failure("INVALID_REQUEST", &id))?,
            )
        } else {
            None
        };
        let digest = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&(kind, &close_id, &create, &close)).expect("request")
            )
        );
        let previous = reconcile(services.workspaces.clone(), device.id.clone(), id.clone())
            .await
            .map_err(|e| failure(&e, &id))?;
        check().map_err(|e| failure(&e, &id))?;
        if let Some(record) = previous {
            if record.kind != kind || record.digest != digest {
                return Err(failure("REQUEST_CONFLICT", &id));
            }
            #[cfg(any(test, feature = "test-support"))]
            {
                let probe = services.workspaces.transaction_probe.read().clone();
                if let Some(probe) = probe {
                    probe(&format!("sessionReplayed:{id}"));
                }
            }
            return Ok(replay(record));
        }
        if let Some(session_id) = &close_id {
            if services.sessions.has_legacy_peer_for_session(session_id) {
                let token = super::server::extract_token(&headers)
                    .ok_or_else(|| failure("UNAUTHORIZED", &id))?;
                check().map_err(|e| failure(&e, &id))?;
                if let Some(closed) = services
                    .sessions
                    .try_close_legacy_peer_http(session_id, &token, &body)
                    .await
                {
                    let (status, body) = closed.map_err(|e| failure(&e, &id))?;
                    check().map_err(|e| failure(&e, &id))?;
                    let status = StatusCode::from_u16(status)
                        .map_err(|_| failure("HOST_UNAVAILABLE", &id))?;
                    return Ok((
                        status,
                        [
                            ("cache-control", "no-store"),
                            ("content-type", "application/json"),
                        ],
                        body,
                    )
                        .into_response());
                }
            }
        }
        let epoch = crate::scoped_contracts::Epoch(state.daemon_epoch.load(Ordering::Acquire));
        let mut created_session: Option<Session> = None;
        if let (Some(session_id), Some(close)) = (close_id, close) {
            if let Err(error) = services
                .sessions
                .close_machine(crate::daemon::session_service::MachineClose {
                    device: &device.id,
                    request: &id,
                    digest: &digest,
                    id: &session_id,
                    expected_epoch: close.daemon_epoch,
                    remove_panes: close.remove_panes,
                    check: check.clone(),
                })
                .await
            {
                let workspaces = services.workspaces.clone();
                let device = device.id.clone();
                let request = id.clone();
                ferryx_foundation::blocking::run_blocking(move || {
                    if workspaces
                        .journal
                        .reconcile(&device, &request)
                        .map_err(ferryx_foundation::ipc_error::IpcError::internal)?
                        .is_some_and(|r| matches!(r.operation, Operation::Pending { .. }))
                    {
                        workspaces
                            .journal
                            .mark_unknown(&device, &request)
                            .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
                    }
                    Ok(())
                })
                .await
                .map_err(|_| failure("OPERATION_OUTCOME_UNKNOWN", &id))?;
                // A peer must see the bare code to know it may try again.
                let code = if error.starts_with("HANDOVER_BUSY") {
                    "HANDOVER_BUSY"
                } else {
                    error.as_str()
                };
                return Err(failure(code, &id));
            }
        } else {
            let request = create.expect("create");
            let identity = super::server::load_gateway_identity(state.clone()).await?;
            let target = RemoteTerminalTarget {
                machine_id: identity.machine_id,
                daemon_epoch: epoch,
                session_id: uuid::Uuid::new_v4().to_string(),
            };
            created_session = services
                .sessions
                .spawn_machine_committed(
                    request,
                    device.id.clone(),
                    digest,
                    target,
                    deadline,
                    check.clone(),
                )
                .await
                .map_err(|refused| match refused.existing_session_id {
                    Some(existing) => {
                        let mut details = serde_json::Map::new();
                        details.insert("existingSessionId".into(), existing.into());
                        if let Some((pid, command)) = refused.survivor {
                            details.insert("survivorPid".into(), pid.into());
                            details.insert("survivorCommand".into(), command.into());
                        }
                        failure_with(&refused.code, &id, details)
                    }
                    None => failure(&refused.code, &id),
                })?;
        }
        check().map_err(|e| failure(&e, &id))?;
        let response = if let Some(session) = created_session {
            // A device may attach what it created without a separate approval.
            let grants = state.device_grants.clone();
            let (owner, workspace, session_id) = (
                device.id.clone(),
                session.workspace_id.clone(),
                session.target.session_id.clone(),
            );
            ferryx_foundation::blocking::run_blocking(move || {
                grants
                    .grant_created_session(&owner, &workspace, &session_id)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)
            })
            .await
            .map_err(|_| failure("OPERATION_OUTCOME_UNKNOWN", &id))?;
            json(201, session)
        } else {
            let record = reconcile(services.workspaces.clone(), device.id.clone(), id.clone())
                .await
                .map_err(|e| failure(&e, &id))?
                .ok_or_else(|| failure("OPERATION_OUTCOME_UNKNOWN", &id))?;
            replay(record)
        };
        #[cfg(any(test, feature = "test-support"))]
        {
            let probe = services.workspaces.transaction_probe.read().clone();
            if let Some(probe) = probe {
                ferryx_foundation::blocking::run_blocking(move || {
                    probe("sessionBeforeResponse");
                    Ok(())
                })
                .await
                .map_err(|_| failure("OPERATION_OUTCOME_UNKNOWN", &id))?;
            }
        }
        check().map_err(|e| failure(&e, &id))?;
        Ok(response)
    });
    tokio::select! {
        biased;
        _ = revoked.wait_for(|v| *v) => Err(failure("UNAUTHORIZED", &operation_id).into()),
        result = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), task) => match result {
            Ok(Ok(result)) => result.map_err(Refusal::from),
            Ok(Err(_)) => Err(failure("OPERATION_OUTCOME_UNKNOWN", &operation_id).into()),
            Err(_) => Err(failure("TIMEOUT", &operation_id).into()),
        }
    }
}

pub async fn list(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Result<Response, Refusal> {
    // `workspaceId` scopes the listing; an absent query lists every workspace.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Scope {
        workspace_id: Option<String>,
    }
    let scope: Scope = axum::extract::Query::try_from_uri(&uri)
        .map(|axum::extract::Query(scope)| scope)
        .map_err(|_| failure("INVALID_REQUEST", &uuid::Uuid::new_v4().to_string()))?;
    read(state, headers, None, scope.workspace_id, None).await
}
pub async fn detail(
    State(state): State<Arc<RemoteGatewayState>>,
    path: Result<Path<String>, axum::extract::rejection::PathRejection>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Result<Response, Refusal> {
    // The epoch the caller's target was issued under. A session that survived a rolling
    // handover is described under that epoch, so the caller's target still matches.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Scope {
        daemon_epoch: Option<String>,
    }
    let requested = axum::extract::Query::<Scope>::try_from_uri(&uri)
        .ok()
        .and_then(|axum::extract::Query(scope)| scope.daemon_epoch)
        .and_then(|epoch| epoch.parse::<u64>().ok());
    read(state, headers, Some(path.map(|p| p.0)), None, requested).await
}
async fn read(
    state: Arc<RemoteGatewayState>,
    headers: HeaderMap,
    path: Option<Result<String, axum::extract::rejection::PathRejection>>,
    workspace: Option<String>,
    requested_epoch: Option<u64>,
) -> Result<Response, Refusal> {
    let id = uuid::Uuid::new_v4().to_string();
    let token = super::server::extract_token(&headers);
    let admission = workspace_api::admit_class(
        state.clone(),
        headers,
        workspace_api::AdmissionClass::SessionRead,
        &id,
    )
    .await?;
    let path = path
        .transpose()
        .map_err(|_| failure("INVALID_REQUEST", &id))?;
    let sessions = state
        .machine_services
        .as_ref()
        .expect("admitted")
        .sessions
        .clone();
    let epoch = crate::scoped_contracts::Epoch(state.daemon_epoch.load(Ordering::Acquire));
    // A device the owner has scoped reads only the sessions its grant covers.
    let scoped = match &token {
        Some(token) => state
            .auth_manager
            .validate_token_async(token)
            .await
            .ok()
            .filter(|device| state.grant_scoped(device)),
        None => None,
    };
    if let (Some(device), Some(path)) = (&scoped, &path) {
        if let Err(refusal) = state.admit_session(device, path).await {
            return Err(super::server::grant_refusal_response(refusal)
                .into_response()
                .into());
        }
    }
    let owner = Arc::clone(&state);
    let deadline = admission.deadline;
    let mut revoked = admission.revoked.clone();
    let cancel = workspace_api::CancelWork(
        Arc::new(AtomicBool::new(false)),
        Arc::new(tokio::sync::Notify::new()),
    );
    let cancelled = cancel.0.clone();
    let request_id = id.clone();
    let task = ferryx_foundation::task::spawn(async move {
        let check = || {
            if *admission.revoked.borrow() {
                return Err("UNAUTHORIZED".to_string());
            }
            if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
                return Err("TIMEOUT".to_string());
            }
            Ok(())
        };
        check()?;
        let response = match path {
            Some(path) => {
                let detail_epoch = requested_epoch
                    .filter(|requested| *requested != 0 && *requested <= epoch.0)
                    .map(crate::scoped_contracts::Epoch)
                    .unwrap_or(epoch);
                match sessions.machine_detail_routed(&path, detail_epoch).await {
                    // An expired answer does not tell a closed pane from a lost one.
                    Ok(SessionDetail::Expired { target }) => match sessions.ended_pane(&path) {
                        Some(end) => ended_failure(end, &request_id),
                        None => json(200, SessionDetail::Expired { target }),
                    },
                    Ok(detail) => json(200, detail),
                    // A recorded end outranks a replacement: no list names an ended pane.
                    Err(code) if code == "SESSION_NOT_FOUND" => {
                        match (sessions.ended_pane(&path), sessions.replaced_session(&path)) {
                            (Some(end), _) => ended_failure(end, &request_id),
                            (None, Some(replacement)) => replaced_failure(replacement, &request_id),
                            (None, None) => return Err(code),
                        }
                    }
                    Err(code) => return Err(code),
                }
            }
            None => {
                let mut rows = sessions.machine_sessions_routed(epoch).await?;
                if let Some(token) = &token {
                    sessions.merge_legacy_peer_sessions(&mut rows, token).await;
                }
                if let Some(workspace) = &workspace {
                    rows.sessions.retain(|row| &row.workspace_id == workspace);
                }
                if let Some(device) = &scoped {
                    rows.sessions.retain(|row| {
                        owner.session_exposed_to_device(
                            &device.id,
                            &row.workspace_id,
                            &row.target.session_id,
                        )
                    });
                }
                json(200, rows)
            }
        };
        check()?;
        Ok::<_, String>(response)
    });
    tokio::select! {
        biased;
        _ = revoked.wait_for(|v| *v) => Err(failure("UNAUTHORIZED", &id).into()),
        result = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), task) => match result {
            Ok(Ok(Ok(response))) => Ok(response),
            Ok(Ok(Err(code))) => Err(failure(&code, &id).into()),
            Ok(Err(_)) => Err(failure("MACHINE_SERVICE_UNAVAILABLE", &id).into()),
            Err(_) => Err(failure("TIMEOUT", &id).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(startup: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "requestId": "3941b9de-b16d-4d9a-ae0a-118f90fd91f4",
            "workspaceId": "project-a",
            "worktree": null,
            "cols": 80,
            "rows": 24,
            "inheritFromSessionId": null,
            "cwdRelative": null,
            "startup": startup
        }))
        .expect("body")
    }

    #[test]
    fn shell_is_accepted_only_on_a_shell_pane() {
        let with_shell = |startup: serde_json::Value, shell: serde_json::Value| {
            let mut value: serde_json::Value = serde_json::from_slice(&body(startup)).unwrap();
            value["shell"] = shell;
            decode_create(&serde_json::to_vec(&value).unwrap())
        };
        let shell = with_shell(serde_json::json!({"kind": "shell"}), "/bin/zsh".into())
            .expect("a shell pane may name its program");
        assert_eq!(shell.shell.as_deref(), Some("/bin/zsh"));
        assert_eq!(
            decode_create(&body(serde_json::json!({"kind": "shell"})))
                .unwrap()
                .shell,
            None
        );
        let resume = serde_json::json!({
            "kind": "agentResume",
            "agentType": "claude",
            "providerSession": {"key": "session_id", "id": "sess-1"}
        });
        assert_eq!(
            with_shell(resume, "/bin/zsh".into()).unwrap_err(),
            "INVALID_REQUEST"
        );
        assert!(with_shell(serde_json::json!({"kind": "shell"}), "a\nb".into()).is_err());
        assert!(with_shell(serde_json::json!({"kind": "shell"}), " ".into()).is_err());
    }

    #[test]
    fn agent_continue_rejects_unknown_keys_client_argv_and_unverified_fork() {
        let ok = decode_create(&body(serde_json::json!({
            "kind": "agentContinue",
            "agentType": "claude",
            "providerSession": {"key": "session_id", "id": "sess-1"},
            "mode": "resume"
        })))
        .expect("claude resume");
        assert!(matches!(
            ok.startup,
            Startup::AgentContinue {
                mode: crate::daemon::protocol::ContinueMode::Resume,
                ..
            }
        ));

        let fork = decode_create(&body(serde_json::json!({
            "kind": "agentContinue",
            "agentType": "codex",
            "providerSession": {"key": "session_id", "id": "sess-2"},
            "mode": "fork"
        })))
        .expect("codex fork");
        assert!(matches!(
            fork.startup,
            Startup::AgentContinue {
                mode: crate::daemon::protocol::ContinueMode::Fork,
                ..
            }
        ));

        for extra in ["argv", "args", "command"] {
            let mut startup = serde_json::json!({
                "kind": "agentContinue",
                "agentType": "claude",
                "providerSession": {"key": "session_id", "id": "sess-1"},
                "mode": "fork"
            });
            startup[extra] = serde_json::json!(["rm", "-rf", "/"]);
            assert_eq!(
                decode_create(&body(startup)).unwrap_err(),
                "INVALID_REQUEST",
                "{extra}"
            );
        }
        assert_eq!(
            decode_create(&body(serde_json::json!({
                "kind": "agentContinue",
                "agentType": "grok",
                "providerSession": {"key": "session_id", "id": "sess-1"},
                "mode": "fork"
            })))
            .unwrap_err(),
            "AGENT_CONTINUE_UNSUPPORTED"
        );
        assert_eq!(
            decode_create(&body(serde_json::json!({
                "kind": "agentContinue",
                "agentType": "grok",
                "providerSession": {"key": "session_id", "id": "sess-1"},
                "mode": "resume"
            })))
            .unwrap()
            .startup,
            decode_create(&body(serde_json::json!({
                "kind": "agentContinue",
                "agentType": "grok",
                "providerSession": {"key": "session_id", "id": "sess-1"},
                "mode": "resume"
            })))
            .unwrap()
            .startup
        );
    }

    #[test]
    fn agent_launch_decodes_confirmed_options_and_rejects_client_argv_and_unconfirmed_flags() {
        let ok = decode_create(&body(serde_json::json!({
            "kind": "agentLaunch",
            "agentType": "claude",
            "model": "opus",
            "effort": "high",
            "permissionMode": "auto-accept-edits"
        })))
        .expect("valid claude agentLaunch");
        assert_eq!(
            ok.startup,
            Startup::AgentLaunch {
                agent_type: "claude".into(),
                model: Some("opus".into()),
                effort: Some("high".into()),
                permission_mode: Some("auto-accept-edits".into()),
            }
        );

        let mut with_shell: serde_json::Value = serde_json::from_slice(&body(serde_json::json!({
            "kind": "agentLaunch",
            "agentType": "claude"
        })))
        .unwrap();
        with_shell["shell"] = serde_json::json!("/bin/zsh");
        assert_eq!(
            decode_create(&serde_json::to_vec(&with_shell).unwrap()).unwrap_err(),
            "INVALID_REQUEST"
        );

        for extra in ["command", "args", "argv", "extra"] {
            let mut startup = serde_json::json!({
                "kind": "agentLaunch",
                "agentType": "claude"
            });
            startup[extra] = serde_json::json!(["rm", "-rf", "/"]);
            assert_eq!(
                decode_create(&body(startup)).unwrap_err(),
                "INVALID_REQUEST",
                "{extra}"
            );
        }

        assert_eq!(
            decode_create(&body(serde_json::json!({
                "kind": "agentLaunch",
                "agentType": "claude",
                "model": "--dangerously-skip-permissions"
            })))
            .unwrap_err(),
            "INVALID_REQUEST"
        );

        assert_eq!(
            decode_create(&body(serde_json::json!({
                "kind": "agentLaunch",
                "agentType": "unknown-agent"
            })))
            .unwrap_err(),
            crate::terminal::launch_startup::AGENT_LAUNCH_UNSUPPORTED
        );

        for unsupported in [
            serde_json::json!({
                "kind": "agentLaunch",
                "agentType": "codex",
                "permissionMode": "auto"
            }),
            serde_json::json!({
                "kind": "agentLaunch",
                "agentType": "omo",
                "permissionMode": "full-access"
            }),
            serde_json::json!({
                "kind": "agentLaunch",
                "agentType": "opencode",
                "effort": "high"
            }),
            serde_json::json!({
                "kind": "agentLaunch",
                "agentType": "aider",
                "model": "gpt-5"
            }),
        ] {
            assert_eq!(
                decode_create(&body(unsupported.clone())).unwrap_err(),
                crate::terminal::launch_startup::AGENT_LAUNCH_UNSUPPORTED,
                "{unsupported}"
            );
        }
    }

    #[test]
    fn agent_launch_failure_codes_map_to_http_422() {
        let req_id = "3941b9de-b16d-4d9a-ae0a-118f90fd91f4";
        assert_eq!(
            failure(
                crate::terminal::launch_startup::AGENT_LAUNCH_UNSUPPORTED,
                req_id
            )
            .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            failure(crate::terminal::launch_startup::AGENT_NOT_INSTALLED, req_id).status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}
