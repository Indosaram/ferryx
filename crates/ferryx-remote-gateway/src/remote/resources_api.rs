//! `GET /api/v1/resources`: this machine's resource sample for a paired desktop.

use std::path::Path;
use std::sync::{Arc, LazyLock};

use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;

use crate::daemon::resource_usage::{
    HostResourceSnapshot, KillProcessError, ResourceSampler, SessionProbe,
};
use crate::remote::state::RemoteGatewayState;
pub use ferryx_daemon_client::remote::resources_api::{
    RESOURCE_PROCESSES_CAPABILITY, RESOURCE_USAGE_CAPABILITY,
};

/// Shared so CPU utilization is differenced against the previous remote read.
pub static SAMPLER: LazyLock<Arc<ResourceSampler>> = LazyLock::new(|| Arc::new(ResourceSampler::new()));

pub async fn read(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    let _admission = match super::workspace_api::admit(state.clone(), headers, false, &id).await {
        Ok(admission) => admission,
        Err(refusal) => return refusal.into(),
    };
    let probes = probes(&state);
    let sampler = Arc::clone(&SAMPLER);
    let disk = ferryx_foundation::runtime_paths::get_runtime_dir();
    let Ok(snapshot) =
        ferryx_foundation::blocking::run_blocking(move || Ok(sampler.sample(&probes, &disk))).await
    else {
        return super::session_api::failure("MACHINE_SERVICE_UNAVAILABLE", &id);
    };
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(placement_value(snapshot)),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessListQuery {
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct KillProcessBody {
    pid: u32,
    #[serde(default)]
    started_at: Option<u64>,
}

fn valid_session_id(session_id: &str) -> bool {
    !session_id.is_empty() && session_id.len() <= 128 && !session_id.chars().any(char::is_control)
}

pub async fn read_processes(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<Query<ProcessListQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    let admission = match super::workspace_api::admit(state.clone(), headers, false, &id).await {
        Ok(admission) => admission,
        Err(refusal) => return refusal.into(),
    };
    let Query(query) = match query {
        Ok(query) => query,
        Err(_) => return super::session_api::failure("INVALID_REQUEST", &id),
    };
    if let Some(ref sid) = query.session_id {
        if !valid_session_id(sid) {
            return super::session_api::failure("INVALID_REQUEST", &id);
        }
    }
    let probes = probes(&state);
    let sampler = Arc::clone(&SAMPLER);
    let session_id = query.session_id;
    let sampled = tokio::time::timeout_at(
        admission.deadline.into(),
        ferryx_foundation::blocking::run_blocking(move || {
            Ok(sampler.sample_processes(&probes, session_id.as_deref(), &[]))
        }),
    )
    .await;
    let mut snapshot = match sampled {
        Ok(Ok(snapshot)) => snapshot,
        Ok(Err(_)) => return super::session_api::failure("MACHINE_SERVICE_UNAVAILABLE", &id),
        Err(_) => return super::session_api::failure("TIMEOUT", &id),
    };
    if *admission.revoked.borrow() {
        return super::session_api::failure("UNAUTHORIZED", &id);
    }
    // Enforce PROCESS_LIST_JSON_MAX_BYTES so runaway sessions or long names degrade cleanly to
    // `truncated: true` instead of exceeding the paired client's response cap.
    let max_bytes = crate::remote::machine_protocol::PROCESS_LIST_JSON_MAX_BYTES;
    let mut encoded = match serde_json::to_vec(&snapshot) {
        Ok(bytes) => bytes,
        Err(_) => return super::session_api::failure("INTERNAL_ERROR", &id),
    };
    while encoded.len() > max_bytes && !snapshot.processes.is_empty() {
        let keep = snapshot.processes.len() * 3 / 4;
        snapshot.processes.truncate(keep);
        snapshot.truncated = true;
        encoded = match serde_json::to_vec(&snapshot) {
            Ok(bytes) => bytes,
            Err(_) => return super::session_api::failure("INTERNAL_ERROR", &id),
        };
    }
    (
        StatusCode::OK,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_TYPE, "application/json"),
        ],
        encoded,
    )
        .into_response()
}

pub async fn kill_process(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    let admission = match super::workspace_api::admit(state.clone(), headers, true, &id).await {
        Ok(admission) => admission,
        Err(refusal) => return refusal.into(),
    };
    let req: KillProcessBody = match crate::remote::machine_protocol::decode_json(
        &body,
        crate::remote::machine_protocol::MACHINE_JSON_MAX_BYTES,
    ) {
        Ok(req) => req,
        Err(crate::remote::machine_protocol::DecodeError::PayloadTooLarge) => {
            return super::session_api::failure("PAYLOAD_TOO_LARGE", &id);
        }
        Err(_) => {
            return super::session_api::failure("INVALID_REQUEST", &id);
        }
    };
    let revoked = admission.revoked.clone();
    let result = tokio::time::timeout_at(
        admission.deadline.into(),
        ferryx_foundation::blocking::run_blocking(move || {
            if *revoked.borrow() {
                return Ok(Err(KillProcessError::PermissionDenied { pid: req.pid }));
            }
            Ok(crate::daemon::resource_usage::kill_process(
                req.pid,
                req.started_at,
                &[],
            ))
        }),
    )
    .await;
    match result {
        Ok(Ok(Ok(()))) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({ "ok": true })),
        )
            .into_response(),
        Ok(Ok(Err(error))) => {
            let code = match error {
                KillProcessError::InvalidPid { .. } => "INVALID_REQUEST",
                KillProcessError::Protected { .. } => "PROCESS_PROTECTED",
                KillProcessError::NotFound { .. } => "PROCESS_NOT_FOUND",
                KillProcessError::IdentityMismatch { .. } => "PROCESS_IDENTITY_MISMATCH",
                KillProcessError::PermissionDenied { .. } => "PERMISSION_DENIED",
                KillProcessError::Io { .. } => "INTERNAL_ERROR",
            };
            super::session_api::failure(code, &id)
        }
        Ok(Err(_)) => super::session_api::failure("MACHINE_SERVICE_UNAVAILABLE", &id),
        Err(_) => super::session_api::failure("TIMEOUT", &id),
    }
}

/// Field placed beside the snapshot: cores a held heavy workload window takes from placement.
pub const HELD_CORES_FIELD: &str = "heldCores";

/// What both the paired route and `AgentControlOp::HostResources` answer with: the snapshot
/// with its paths redacted, plus [`HELD_CORES_FIELD`].
pub fn placement_value(snapshot: HostResourceSnapshot) -> serde_json::Value {
    let held_cores = crate::daemon::workload_window::global().held_cores(snapshot.cpu_count);
    let mut value = serde_json::to_value(redact_paths(snapshot)).unwrap_or(serde_json::Value::Null);
    if let Some(fields) = value.as_object_mut() {
        fields.insert(HELD_CORES_FIELD.into(), serde_json::json!(held_cores));
    }
    value
}

/// This machine's host-wide reading (no process table) for `AgentControlOp::HostResources`.
pub async fn host_resources(
) -> Result<serde_json::Value, ferryx_foundation::ipc_error::IpcError> {
    let sampler = Arc::clone(&SAMPLER);
    let disk = ferryx_foundation::runtime_paths::get_runtime_dir();
    let snapshot =
        ferryx_foundation::blocking::run_blocking(move || Ok(sampler.sample_host(&disk))).await?;
    Ok(placement_value(snapshot))
}

/// The same host-wide reading for a synchronous caller (the hub's lane admission gate), from
/// the shared sampler so its CPU figure is differenced against every other read. Blocking.
pub fn sample_host_blocking() -> HostResourceSnapshot {
    SAMPLER.sample_host(&ferryx_foundation::runtime_paths::get_runtime_dir())
}

fn probes(state: &RemoteGatewayState) -> Vec<SessionProbe> {
    let terminals = &state.terminal_service;
    terminals
        .list_sessions()
        .into_iter()
        .filter_map(|session_id| {
            let session = terminals.get_session(&session_id)?;
            Some(SessionProbe {
                session_id,
                pid: session.pid(),
                worktree_path: session
                    .worktree_path()
                    .map(|path| path.to_string_lossy().into_owned()),
            })
        })
        .collect()
}

/// Remote endpoints never expose absolute paths: only the worktree directory name and
/// sanitized process basenames leave.
pub fn redact_paths(mut snapshot: HostResourceSnapshot) -> HostResourceSnapshot {
    for session in &mut snapshot.sessions {
        session.worktree_path = session.worktree_path.take().and_then(|path| {
            Path::new(&path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        });
        session.process_name = session
            .process_name
            .take()
            .map(|name| crate::daemon::resource_usage::sanitize_process_name(&name))
            .filter(|name| !name.is_empty());
        for proc in &mut session.processes {
            proc.name = crate::daemon::resource_usage::sanitize_process_name(&proc.name);
        }
        session.processes.retain(|proc| !proc.name.is_empty());
    }
    for proc in &mut snapshot.top_processes {
        proc.name = crate::daemon::resource_usage::sanitize_process_name(&proc.name);
    }
    snapshot.top_processes.retain(|proc| !proc.name.is_empty());
    snapshot.host_name = snapshot
        .host_name
        .take()
        .map(|name| crate::daemon::resource_usage::sanitize_host_name(&name))
        .filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case("localhost"));
    snapshot
}

